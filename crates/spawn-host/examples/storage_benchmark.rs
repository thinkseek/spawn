//! End-to-end storage benchmark for Spawn's pure-Rust [`D6Workspace`] adapter.
//!
//! Reads ONLY `SPAWN_BENCH_DATABASE_URL` (never `SPAWN_DATABASE_URL`), runs D6
//! workspace/transcript/CAS/merge/landing/crash-drill checks, and prints one JSON report.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_cas::{
    CHUNK_AVG, CHUNK_MAX, Digest, GIT_POINTER_THRESHOLD, GitOid, Snapshot, TreeEntryKind,
    TreeMutation, git_blob_oid_of_bytes, git_pointer_bytes, sha256_of,
};
use spawn_core::id::{AgentId, BranchName, WorkspaceId};
use spawn_core::port::{BaseMerge, Commit, TranscriptArchive, WorkspaceStore};
use spawn_host::d6_workspace::L1TmpfsPolicy;
use spawn_host::merkle_merge::merge_snapshots;
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, D6Workspace, LedgerRef, LedgerSnapshot,
    LocalTranscriptArchive, RefLedger, format_commit_body, git_command, reconcile_refs_journal,
};
use spawn_postgres::{ConnectOptions, PostgresStore, RefKind, resolve_passfile_path};

type BenchResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
type ChunkedBlob = (Digest, u64, usize);

const USAGE: &str = "spawn storage benchmark\n\n\
Usage: cargo run --release -p spawn-host --example storage_benchmark -- [options]\n\n\
  --root <new-directory>        Scratch root (default: a unique temporary path)\n\
  --source-revision <sha>       Spawn source revision recorded in the report\n\
  --backend <d6>                Storage backend (default: d6)\n\
  --concurrency <n>             Concurrent branch workers (default: 1)\n\
  --pg-pool-size <n>            Shared PG connection pool size for d6 (0 = 1/worker)\n\
  --tmpfs-root <directory>      Enable bounded L1 tmpfs upperdir root for d6\n\
  --tmpfs-budget-mb <n>         L1 tmpfs budget in MiB when --tmpfs-root is set (default: 2048)\n\
  --iterations <n>              Measured cycles per worker (default: 40)\n\
  --warmup <n>                  Warm-up cycles per worker (default: 5)\n\
  --files <n>                   Workspace files (default: 512)\n\
  --file-bytes <n>              Bytes per workspace file (default: 4096)\n\
  --edits <n>                   Files changed before each checkpoint (default: 4)\n\
  --transcript-bytes <n>        Durable transcript append per cycle (default: 16384)\n\
  --oversized-file-bytes <n>    Add a file over the cap (must exceed --file-bytes)\n\
  --recreate-every <n>          Drop the branch before every nth checkpoint; 0 disables\n\
  --remount-every <n>           Unmount/mount every n cycles; 0 disables (default: 0)\n\
  --land-branches               Concurrently 3-way merge and land all worker branches onto main\n\
  --land-payload-bytes <n>      Unique branch deliverable bytes per landing (default: 131072)\n\
  --crash-restart-drill         Run cross-process SIGKILL + torn-journal + reopen drill\n\
  --save-crash-manifest <path>  Write crash manifest JSON for post-PG-restart verification\n\
  --keep                        Keep the scratch root after a successful run\n\
  --help                        Show this help\n\n\
SPAWN_BENCH_DATABASE_URL is required: the benchmark is D6-only.\n";

const LAND_DELTA_SLO_BYTES: u64 = 50 * 1024 * 1024;
const BRANCH_INIT_FILES: usize = 4;
const CDC_DEDUP_MIN_RATIO: f64 = 2.0;
const CDC_FIXED_BLOCK_MAX_RATIO: f64 = 1.2;
const TORN_JOURNAL_TAIL: &[u8] =
    b"{\"seq\":99999999,\"project\":\"proj-bench\",\"name\":\"branch/torn";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScratchCleanup {
    Remove,
    Keep,
}

#[derive(Debug)]
struct Config {
    root: Option<PathBuf>,
    source_revision: Option<String>,
    concurrency: usize,
    pg_pool_size: usize,
    tmpfs_root: Option<PathBuf>,
    tmpfs_budget_mb: u64,
    iterations: usize,
    warmup: usize,
    files: usize,
    file_bytes: usize,
    edits: usize,
    transcript_bytes: usize,
    oversized_file_bytes: Option<usize>,
    recreate_every: usize,
    remount_every: usize,
    land_branches: bool,
    land_payload_bytes: usize,
    crash_restart_drill: bool,
    save_crash_manifest: Option<PathBuf>,
    cleanup: ScratchCleanup,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: None,
            source_revision: None,
            concurrency: 1,
            pg_pool_size: 0,
            tmpfs_root: None,
            tmpfs_budget_mb: 2048,
            iterations: 40,
            warmup: 5,
            files: 512,
            file_bytes: 4096,
            edits: 4,
            transcript_bytes: 16 * 1024,
            oversized_file_bytes: None,
            recreate_every: 0,
            remount_every: 0,
            land_branches: false,
            land_payload_bytes: 128 * 1024,
            crash_restart_drill: false,
            save_crash_manifest: None,
            cleanup: ScratchCleanup::Remove,
        }
    }
}

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn u64_to_f64(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(value & 0xffff_ffff).unwrap_or(u32::MAX);
    f64::from(hi) * 4_294_967_296.0 + f64::from(lo)
}

fn epoch_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn write_file(path: &Path, bytes: impl AsRef<[u8]>) -> BenchResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn next_arg(args: &mut impl Iterator<Item = String>, name: &str) -> BenchResult<String> {
    args.next()
        .ok_or_else(|| format!("{name} needs a value").into())
}

fn number<T: std::str::FromStr>(
    args: &mut impl Iterator<Item = String>,
    name: &str,
) -> BenchResult<T> {
    next_arg(args, name)?
        .parse()
        .map_err(|_| format!("{name} needs a positive whole number").into())
}

fn validate_config(c: &Config) -> BenchResult<()> {
    if c.concurrency == 0
        || c.iterations == 0
        || c.files == 0
        || c.file_bytes == 0
        || c.edits == 0
        || c.edits > c.files
        || c.transcript_bytes == 0
        || c.land_payload_bytes == 0
    {
        return Err(
            "concurrency, iterations, files, file-bytes, edits, transcript-bytes and land-payload-bytes must be positive; edits cannot exceed files"
                .into(),
        );
    }
    if c.oversized_file_bytes.is_some_and(|b| b <= c.file_bytes) {
        return Err("--oversized-file-bytes must exceed --file-bytes".into());
    }
    if c.oversized_file_bytes.is_some() && c.remount_every > 0 {
        return Err("--oversized-file-bytes cannot be combined with --remount-every".into());
    }
    if c.recreate_every > 0 {
        return Err("--recreate-every is not supported on pure D6 storage".into());
    }
    if c.save_crash_manifest.is_some() && !c.crash_restart_drill {
        return Err("--save-crash-manifest requires --crash-restart-drill".into());
    }
    if let Some(rev) = &c.source_revision
        && (rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("--source-revision must be a full 40-character Git commit id".into());
    }
    let last_cycle = c
        .warmup
        .checked_add(c.iterations)
        .and_then(|n| n.checked_sub(1))
        .ok_or("warmup plus iterations is too large")?;
    let min_bytes = format!("// cycle={last_cycle} edit={} worker=999\n", c.edits - 1).len();
    if c.file_bytes < min_bytes {
        return Err(
            format!("--file-bytes must be at least {min_bytes} to hold the edit marker").into(),
        );
    }
    Ok(())
}

fn parse_config() -> BenchResult<Option<Config>> {
    let mut c = Config::default();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => c.root = Some(PathBuf::from(next_arg(&mut args, &arg)?)),
            "--source-revision" => c.source_revision = Some(next_arg(&mut args, &arg)?),
            "--backend" => match next_arg(&mut args, &arg)?.as_str() {
                "d6" => {}
                "git" => {
                    return Err(
                        "storage backend \"git\" was retired; only \"d6\" is supported".into(),
                    );
                }
                other => {
                    return Err(format!("invalid --backend {other:?}; only d6 is supported").into());
                }
            },
            "--concurrency" => c.concurrency = number(&mut args, &arg)?,
            "--pg-pool-size" => c.pg_pool_size = number(&mut args, &arg)?,
            "--tmpfs-root" => c.tmpfs_root = Some(PathBuf::from(next_arg(&mut args, &arg)?)),
            "--tmpfs-budget-mb" => c.tmpfs_budget_mb = number(&mut args, &arg)?,
            "--iterations" => c.iterations = number(&mut args, &arg)?,
            "--warmup" => c.warmup = number(&mut args, &arg)?,
            "--files" => c.files = number(&mut args, &arg)?,
            "--file-bytes" => c.file_bytes = number(&mut args, &arg)?,
            "--edits" => c.edits = number(&mut args, &arg)?,
            "--transcript-bytes" => c.transcript_bytes = number(&mut args, &arg)?,
            "--oversized-file-bytes" => c.oversized_file_bytes = Some(number(&mut args, &arg)?),
            "--recreate-every" => c.recreate_every = number(&mut args, &arg)?,
            "--remount-every" => c.remount_every = number(&mut args, &arg)?,
            "--land-branches" => c.land_branches = true,
            "--land-payload-bytes" => c.land_payload_bytes = number(&mut args, &arg)?,
            "--crash-restart-drill" => c.crash_restart_drill = true,
            "--save-crash-manifest" => {
                c.save_crash_manifest = Some(PathBuf::from(next_arg(&mut args, &arg)?));
            }
            "--keep" => c.cleanup = ScratchCleanup::Keep,
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown option {arg:?}\n\n{USAGE}").into()),
        }
    }
    validate_config(&c)?;
    Ok(Some(c))
}

struct Scratch {
    root: PathBuf,
    tmpfs_root: Option<PathBuf>,
    keep: bool,
}

impl Scratch {
    fn new(configured: Option<PathBuf>, tmpfs: Option<PathBuf>, keep: bool) -> BenchResult<Self> {
        let root = configured.unwrap_or_else(|| {
            env::temp_dir().join(format!(
                "spawn-storage-benchmark-{}-{:x}",
                std::process::id(),
                epoch_nanos()
            ))
        });
        fs::create_dir(&root)?;
        if let Some(t) = &tmpfs {
            fs::create_dir_all(t)?;
        }
        Ok(Self {
            root,
            tmpfs_root: tmpfs,
            keep,
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.root);
            if let Some(t) = &self.tmpfs_root {
                let _ = fs::remove_dir_all(t);
            }
        }
    }
}

#[derive(Default, Clone)]
struct Samples(BTreeMap<&'static str, Vec<f64>>);

impl Samples {
    fn push(&mut self, op: &'static str, elapsed: Duration) {
        self.0
            .entry(op)
            .or_default()
            .push(elapsed.as_secs_f64() * 1000.0);
    }

    fn merge_from(&mut self, other: Self) {
        for (k, mut v) in other.0 {
            self.0.entry(k).or_default().append(&mut v);
        }
    }

    fn report(&self) -> BenchResult<Value> {
        self.0
            .iter()
            .map(|(k, v)| Ok(((*k).to_string(), summary(v)?)))
            .collect()
    }
}

fn sample_count(count: usize) -> BenchResult<f64> {
    Ok(f64::from(u32::try_from(count)?))
}

fn percentile(sorted: &[f64], pct: u32) -> BenchResult<f64> {
    let len = u128::try_from(sorted.len())?;
    let idx = usize::try_from(
        (len * u128::from(pct))
            .div_ceil(100)
            .saturating_sub(1)
            .min(len - 1),
    )?;
    Ok(sorted[idx])
}

fn summary(values: &[f64]) -> BenchResult<Value> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let sum: f64 = sorted.iter().sum();
    Ok(json!({
        "n": sorted.len(),
        "min_ms": sorted[0],
        "p50_ms": percentile(&sorted, 50)?,
        "p95_ms": percentile(&sorted, 95)?,
        "p99_ms": percentile(&sorted, 99)?,
        "max_ms": sorted[sorted.len() - 1],
        "mean_ms": sum / sample_count(sorted.len())?,
    }))
}

#[derive(Default, Clone, Copy)]
struct DirStats {
    bytes: u64,
    files: u64,
}

impl DirStats {
    fn to_json(self) -> Value {
        json!({"bytes": self.bytes, "files": self.files})
    }
}

fn walk_dir_stats(root: &Path, strict: bool) -> BenchResult<DirStats> {
    if strict {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(format!("{} is not a directory", root.display()).into());
        }
    } else if !root.exists() {
        return Ok(DirStats::default());
    }
    let (mut pending, mut stats) = (vec![root.to_path_buf()], DirStats::default());
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if strict && kind.is_symlink() {
                return Err(format!("unexpected symlink in CAS: {}", path.display()).into());
            }
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                stats.bytes = stats.bytes.saturating_add(entry.metadata()?.len());
                stats.files += 1;
            } else if strict {
                return Err(format!("unexpected file type in CAS: {}", path.display()).into());
            }
        }
    }
    Ok(stats)
}

fn fill_mixed_payload(seed: u64, marker: &str, size: usize) -> Vec<u8> {
    let mut out = vec![0_u8; size];
    let mut pos = marker.len().min(size);
    out[..pos].copy_from_slice(&marker.as_bytes()[..pos]);
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut block_idx = 0_u64;
    while pos < size {
        if block_idx.is_multiple_of(3) {
            let hdr = format!(
                "// block={block_idx:06} seed={seed:016x} token={:016x}\n",
                next_u64()
            );
            let n = hdr.len().min(size - pos);
            out[pos..pos + n].copy_from_slice(&hdr.as_bytes()[..n]);
            pos += n;
        } else {
            let len = (size - pos).min(1536);
            for chunk in out[pos..pos + len].chunks_mut(8) {
                chunk.copy_from_slice(&next_u64().to_le_bytes()[..chunk.len()]);
            }
            pos += len;
        }
        block_idx += 1;
    }
    out
}

fn build_shifted_oversized_payload(base: &[u8], idx: usize) -> Vec<u8> {
    let offset = (4096 + idx * 137).min(base.len());
    let ins = fill_mixed_payload(
        0x5348_4946_u64 ^ ((idx as u64).wrapping_add(1) << 24),
        &format!("// fastcdc-shift branch={idx} offset={offset}\n"),
        383 + idx * 97,
    );
    [&base[..offset], &ins, &base[offset..]].concat()
}

fn edit_workspace(ws: &Path, c: &Config, idx: usize, cycle: usize) -> BenchResult<u64> {
    let mut written = 0_u64;
    for edit in 0..c.edits {
        let slot = ((cycle * c.edits + edit) % c.files.max(1)) % 16;
        let seed = ((idx as u64).wrapping_add(1) << 40)
            ^ ((cycle as u64).wrapping_add(1) << 16)
            ^ ((edit as u64).wrapping_add(1) << 1)
            ^ 0x4544_4954;
        let payload = fill_mixed_payload(
            seed,
            &format!("// cycle={cycle} edit={edit} worker={idx}\n"),
            c.file_bytes,
        );
        written = written.saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
        write_file(
            &ws.join(format!("branches/w{idx:03}/work_{slot:04}.txt")),
            payload,
        )?;
    }
    Ok(written)
}

fn git_version() -> String {
    git_command("git")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map_or_else(
            || "unknown".into(),
            |o| String::from_utf8_lossy(&o.stdout).trim().into(),
        )
}

fn binary_sha256() -> BenchResult<String> {
    let out = Command::new("sha256sum")
        .arg(env::current_exe()?)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "sha256sum failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    let ans = String::from_utf8_lossy(&out.stdout);
    let hash = ans.split_whitespace().next().unwrap_or_default();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("sha256sum returned an invalid binary hash".into());
    }
    Ok(hash.into())
}

struct PgRefLedger {
    pg: Arc<PostgresStore>,
}

fn parse_pg_snapshot(r: spawn_postgres::SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
    Ok(LedgerSnapshot {
        id: Digest::parse(&r.id)?,
        git_oid: GitOid::parse_hex(&r.git_oid)?,
        tree: Digest::parse(&r.tree)?,
        parents: r
            .parents
            .iter()
            .map(|p| Digest::parse(p))
            .collect::<Result<_, _>>()?,
        project: r.project,
        created_at_ms: r.created_at_ms,
    })
}

fn ledger_err(e: impl std::fmt::Display) -> D6StoreError {
    D6StoreError::Ledger(e.to_string())
}

impl RefLedger for PgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let ps: Vec<String> = parents.iter().map(Digest::to_string).collect();
        let out = self
            .pg
            .record_snapshot(
                &id.to_string(),
                &git_oid.to_hex(),
                &tree.to_string(),
                &ps,
                project,
                created_at_ms,
            )
            .map_err(ledger_err)?;
        Ok(Digest::parse(&out)?)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.pg
            .get_snapshot(&id.to_string())
            .map_err(ledger_err)?
            .map(parse_pg_snapshot)
            .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.pg
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(ledger_err)?
            .map(parse_pg_snapshot)
            .transpose()
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let pg_kind = match kind {
            D6RefKind::Main => RefKind::Main,
            D6RefKind::Branch => RefKind::Branch,
            D6RefKind::Wip => RefKind::Wip,
            D6RefKind::Tag => RefKind::Tag,
        };
        let exp = expected.map(Digest::to_string);
        let seq = self
            .pg
            .cas_ref(
                project,
                name,
                pg_kind,
                exp.as_deref(),
                &new_snapshot.to_string(),
                reason,
            )
            .map_err(ledger_err)?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger("negative seq".into()))
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp = expected_base.map(Digest::to_string);
        let seq = self
            .pg
            .land_main_ref(
                project,
                name,
                exp.as_deref(),
                &new_snapshot.to_string(),
                task_id,
                reason,
            )
            .map_err(ledger_err)?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger("negative seq".into()))
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.pg
            .list_refs(project)
            .map_err(ledger_err)?
            .into_iter()
            .map(|r| {
                let kind = match r.kind {
                    RefKind::Main => D6RefKind::Main,
                    RefKind::Branch => D6RefKind::Branch,
                    RefKind::Wip => D6RefKind::Wip,
                    RefKind::Tag => D6RefKind::Tag,
                };
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind,
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.pg.list_d6_projects().map_err(ledger_err)
    }
}

fn create_mission(pg: &PostgresStore, title: &str, source: &str) -> BenchResult<i64> {
    let m = pg.mission_add(title, &json!([source]), "human")?;
    pg.mission_configure(m, Some("/scenarios"), "gate", None, None, &[])?;
    Ok(m)
}

fn assign_reported_task(
    pg: &PostgresStore,
    mission: i64,
    worker: &str,
    title: &str,
) -> BenchResult<i64> {
    let task = pg.task_assign(mission, "ephemeral", worker, title, "default")?;
    pg.task_delivered(task, 1)?;
    let _ = pg.task_reported(task, "done")?;
    Ok(task)
}

fn record_task_gated(
    pg: &PostgresStore,
    task_id: i64,
    project: &str,
    base_oid: &GitOid,
    candidate_oid: &GitOid,
) -> BenchResult<()> {
    pg.integrator_record(&json!({
        "type": "task.gated", "id": task_id, "revision": 0, "verdict": "accepted",
        "base": base_oid.to_hex(), "candidate": candidate_oid.to_hex(), "project": project,
    }))?;
    Ok(())
}

fn publish_snapshot(
    cas: &CasMerkleStore,
    ledger: &PgRefLedger,
    project: &str,
    tree: &Digest,
    parents: &[&LedgerSnapshot],
    ts_ms: i64,
    msg: &str,
) -> BenchResult<(Digest, GitOid)> {
    let stamp = format!("spawn <bench@localhost> {} +0000", ts_ms / 1000);
    let snap = Snapshot {
        tree: tree.clone(),
        parents: parents.iter().map(|p| p.id.clone()).collect(),
        commit_body: format_commit_body(&stamp, &stamp, msg),
    };
    let snap_id = cas.cas().put_merkle_snapshot(&snap)?;
    let parent_oids: Vec<GitOid> = parents.iter().map(|p| p.git_oid).collect();
    let oid = cas.project_snapshot_oid(&snap, &parent_oids)?;
    let _ = ledger.record_snapshot(&snap_id, &oid, tree, &snap.parents, project, ts_ms)?;
    Ok((snap_id, oid))
}

fn d6_seed_initial_main(
    store: &D6Workspace<PgRefLedger>,
    ledger: &PgRefLedger,
    cas: &CasMerkleStore,
    project: &str,
    config: &Config,
) -> BenchResult<u64> {
    let _ = store.ensure_branch(&BranchName::new("agent_bench_bootstrap")?, None)?;
    let main0 = store.main_snapshot()?.ok_or("bootstrap main missing")?;
    let mut blobs = Vec::with_capacity(config.files + 3);
    let mut put = |path: Vec<Vec<u8>>, data: &[u8]| -> BenchResult<()> {
        let (d, len) = cas.put_bytes_blob(data)?;
        blobs.push((path, d, len));
        Ok(())
    };
    put(vec![b".gitignore".to_vec()], b"*.tmp\n")?;
    put(vec![b"README.md".to_vec()], b"benchmark base main\n")?;
    for i in 0..config.files {
        let seed = 0x5345_4544_u64.wrapping_mul((i as u64).wrapping_add(1));
        let payload = fill_mixed_payload(
            seed,
            &format!("// base-main index={i}\n"),
            config.file_bytes,
        );
        put(
            vec![
                b"tree".to_vec(),
                format!("{:04}", i % 32).into_bytes(),
                format!("{i:06}.txt").into_bytes(),
            ],
            &payload,
        )?;
    }
    if let Some(bytes) = config.oversized_file_bytes {
        put(
            vec![b"oversized.bin".to_vec()],
            &fill_mixed_payload(0x4F56_4552_5349_5A45, "BINv1\n", bytes),
        )?;
    }
    let logical_bytes = blobs
        .iter()
        .fold(0_u64, |acc, (_, _, sz)| acc.saturating_add(*sz));
    let mutations: Vec<TreeMutation> = blobs
        .into_iter()
        .map(|(path, d, size)| TreeMutation::Upsert {
            path,
            kind: TreeEntryKind::File,
            id: d.as_bytes(),
            size,
        })
        .collect();
    let tree = cas.apply_mutations(&main0.tree, &mutations)?;
    let (snap_id, oid) = publish_snapshot(
        cas,
        ledger,
        project,
        &tree,
        &[&main0],
        1_700_000_010_000,
        "benchmark: seed main\n",
    )?;
    let mission = create_mission(&ledger.pg, "D6 benchmark gate", "/tmp/d6-bench-seed.git")?;
    let task_id = assign_reported_task(&ledger.pg, mission, "w_bench", "land benchmark main")?;
    record_task_gated(&ledger.pg, task_id, project, &main0.git_oid, &oid)?;
    let _ = store.land_main_snapshot(Some(&main0.id), &snap_id, Some(task_id), "seed main")?;
    store.main_snapshot()?.ok_or("seeded main vanished")?;
    Ok(logical_bytes)
}

struct WorkerState {
    idx: usize,
    branch: BranchName,
    workspace: WorkspaceId,
    archive: LocalTranscriptArchive,
    agent: AgentId,
    transcript_offset: u64,
    transcript_payload: Vec<u8>,
    database: Option<Arc<PostgresStore>>,
    single_worker: bool,
    last_database_event: Option<i64>,
    samples: Samples,
    cycle_times: Vec<f64>,
}

impl WorkerState {
    fn new(
        idx: usize,
        config: &Config,
        archive_root: &Path,
        branch: BranchName,
        workspace: WorkspaceId,
        database: Option<Arc<PostgresStore>>,
    ) -> BenchResult<Self> {
        let mut payload = fill_mixed_payload(
            0x5452_414E ^ (idx as u64),
            &format!("// transcript worker={idx}\n"),
            config.transcript_bytes,
        );
        payload[config.transcript_bytes - 1] = b'\n';
        Ok(Self {
            idx,
            branch,
            workspace,
            archive: LocalTranscriptArchive::new(archive_root.join(format!("w{idx}"))),
            agent: AgentId::new(format!("agent_storage_benchmark_{idx}"))?,
            transcript_offset: 0,
            transcript_payload: payload,
            database,
            single_worker: config.concurrency == 1,
            last_database_event: None,
            samples: Samples::default(),
            cycle_times: Vec::with_capacity(config.iterations),
        })
    }

    fn append_transcript(&mut self, measured: bool) -> BenchResult<()> {
        let t0 = Instant::now();
        self.archive.append(
            &self.agent,
            "storage-benchmark",
            0,
            self.transcript_offset,
            &self.transcript_payload,
        )?;
        let dur = t0.elapsed();
        self.transcript_offset = self
            .transcript_offset
            .checked_add(u64::try_from(self.transcript_payload.len())?)
            .ok_or("transcript offset overflow")?;
        if measured {
            self.samples.push("transcript_append", dur);
        }
        Ok(())
    }

    fn database_cycle(&mut self, cycle: usize, measured: bool) -> BenchResult<()> {
        let Some(db) = self.database.as_deref() else {
            return Ok(());
        };
        let t0 = Instant::now();
        let ev = db.host_record(&json!({
            "type": "host.storage", "archive_bytes": self.transcript_offset,
            "archive_files": 1, "projects_bytes": 0, "projects_files": 0, "benchmark_cycle": cycle,
        }))?;
        let app_dur = t0.elapsed();
        if self.last_database_event.is_some_and(|prev| ev <= prev) {
            return Err(format!("cycle {cycle}: database event ids did not advance").into());
        }
        self.last_database_event = Some(ev);
        if measured {
            self.samples.push("postgres_append", app_dur);
        }
        let t1 = Instant::now();
        let read_bytes = db.host_storage(0, i64::MAX)?["before"]["archive_bytes"].as_u64();
        let read_dur = t1.elapsed();
        let ok = if self.single_worker {
            read_bytes == Some(self.transcript_offset)
        } else {
            read_bytes.is_some_and(|b| b > 0)
        };
        if !ok {
            return Err(
                format!("cycle {cycle}: database read did not return latest sample").into(),
            );
        }
        if measured {
            self.samples.push("postgres_read", read_dur);
        }
        Ok(())
    }

    fn verify_transcript(&self) -> BenchResult<()> {
        let restored = self.archive.read(
            &self.agent,
            "storage-benchmark",
            0,
            0,
            usize::try_from(self.transcript_offset).unwrap_or(usize::MAX),
        )?;
        if u64::try_from(restored.len()) != Ok(self.transcript_offset)
            || restored.get(restored.len() - self.transcript_payload.len()..)
                != Some(self.transcript_payload.as_slice())
        {
            return Err("the transcript archive failed its final content check".into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct AlwaysOnD6State {
    land_deltas: Vec<u64>,
    land_cas_retries: usize,
    merged_files_verified: usize,
    fastcdc_chunked_files: usize,
    fastcdc_chunks_count: usize,
    cdc_shifted_files: usize,
    cdc_shifted_logical_bytes: u64,
    cdc_unique_stored_bytes: u64,
    cdc_fixed_block_unique_bytes: u64,
    cdc_dedup_ratio: f64,
    cdc_fixed_block_dedup_ratio: f64,
    crash_drill: Option<Value>,
}

fn cas_blob_disk_bytes(
    cas: &spawn_cas::Store,
    digest: &Digest,
    seen: &mut BTreeSet<Digest>,
) -> BenchResult<u64> {
    if !seen.insert(digest.clone()) {
        return Ok(0);
    }
    let idx_path = cas.chunk_index_path(digest);
    if !idx_path.is_file() {
        return Ok(fs::metadata(cas.object_path(digest))?.len());
    }
    let mut bytes = fs::metadata(&idx_path)?.len();
    for chunk in cas.read_chunk_index(digest)?.chunks {
        if seen.insert(chunk.id.clone()) {
            bytes = bytes.saturating_add(fs::metadata(cas.object_path(&chunk.id))?.len());
        }
    }
    Ok(bytes)
}

struct FixedBlockHasher {
    buf: Vec<u8>,
    unique: BTreeMap<Digest, u64>,
}

impl FixedBlockHasher {
    fn flush_block(&mut self) {
        if !self.buf.is_empty() {
            let len = u64::try_from(self.buf.len()).unwrap_or(u64::MAX);
            self.unique.entry(sha256_of(&self.buf)).or_insert(len);
            self.buf.clear();
        }
    }
}

impl Write for FixedBlockHasher {
    fn write(&mut self, mut src: &[u8]) -> std::io::Result<usize> {
        let total = src.len();
        while !src.is_empty() {
            let take = src.len().min(CHUNK_AVG.saturating_sub(self.buf.len()));
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() == CHUNK_AVG {
                self.flush_block();
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn collect_tree_digests(
    store: &CasMerkleStore,
    root: &Digest,
    out: &mut BTreeSet<Digest>,
) -> BenchResult<()> {
    if !out.insert(root.clone()) {
        return Ok(());
    }
    for entry in &store.read_tree_cached(root)?.entries {
        if entry.kind == TreeEntryKind::Dir
            && let Some(sub) = entry.digest()
        {
            collect_tree_digests(store, &sub, out)?;
        }
    }
    Ok(())
}

fn measure_landing_closure_bytes(
    cas: &CasMerkleStore,
    before_tree: &Digest,
    after_tree: &Digest,
    snap_id: &Digest,
    journal_line_bytes: u64,
) -> BenchResult<u64> {
    let (mut before_trees, mut after_trees) = (BTreeSet::new(), BTreeSet::new());
    collect_tree_digests(cas, before_tree, &mut before_trees)?;
    collect_tree_digests(cas, after_tree, &mut after_trees)?;
    let (before_flat, after_flat) = (
        cas.flatten_tree(before_tree)?,
        cas.flatten_tree(after_tree)?,
    );
    let mut counted = BTreeSet::new();
    let mut total = fs::metadata(cas.cas().object_path(snap_id))?
        .len()
        .saturating_add(journal_line_bytes);
    for td in after_trees.difference(&before_trees) {
        let p = cas.cas().object_path(td);
        if p.exists() {
            total = total.saturating_add(fs::metadata(&p)?.len());
        }
    }
    for (path, entry) in after_flat {
        let unchanged = before_flat.get(&path).is_some_and(|p| {
            p.kind == entry.kind && p.size == entry.size && p.digest() == entry.digest()
        });
        if !unchanged && let Some(d) = entry.digest() {
            total = total.saturating_add(cas_blob_disk_bytes(cas.cas(), &d, &mut counted)?);
        }
    }
    Ok(total)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CrashAck {
    branch: String,
    snapshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CrashManifest {
    project: String,
    schema: String,
    cas_root: PathBuf,
    disk_root: PathBuf,
    ack_path: PathBuf,
    expected_main: String,
    expected_branches: Vec<(String, String)>,
    expected_crash_branches: Vec<(String, String)>,
    acked_snapshots: Vec<String>,
    min_journal_entries: usize,
    torn_tail_bytes: u64,
}

struct CrashHandles {
    manifest: CrashManifest,
    cas: Arc<CasMerkleStore>,
    ledger: Arc<PgRefLedger>,
    ws: D6Workspace<PgRefLedger>,
}

#[allow(clippy::disallowed_methods)]
impl CrashHandles {
    fn open(manifest_path: &Path) -> BenchResult<Self> {
        let url = env::var("SPAWN_BENCH_DATABASE_URL")?;
        let manifest: CrashManifest = serde_json::from_str(&fs::read_to_string(manifest_path)?)?;
        let cas = Arc::new(CasMerkleStore::open(&manifest.cas_root)?);
        let pg = PostgresStore::connect_in_schema_with_options(
            &url,
            &manifest.schema,
            &bench_connect(),
        )?;
        let ledger = Arc::new(PgRefLedger { pg: Arc::new(pg) });
        let ws = D6Workspace::new(
            &manifest.project,
            &manifest.disk_root,
            cas.clone(),
            ledger.clone(),
            u64::MAX,
        );
        Ok(Self {
            manifest,
            cas,
            ledger,
            ws,
        })
    }
}

fn is_snapshot_ancestor(
    cas: &CasMerkleStore,
    descendant: &Digest,
    ancestor: &Digest,
) -> BenchResult<bool> {
    if descendant == ancestor {
        return Ok(true);
    }
    let (mut seen, mut stack) = (BTreeSet::new(), vec![descendant.clone()]);
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        for parent in cas.cas().get_commit_object(&cur)?.parents() {
            if parent == ancestor {
                return Ok(true);
            }
            stack.push(parent.clone());
        }
    }
    Ok(false)
}

fn inject_torn_journal_tail(journal_path: &Path) -> BenchResult<u64> {
    let mut f = fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(journal_path)?;
    f.write_all(TORN_JOURNAL_TAIL)?;
    f.sync_all()?;
    Ok(u64::try_from(TORN_JOURNAL_TAIL.len())?)
}

fn read_complete_crash_acks(ack_path: &Path) -> BenchResult<Vec<CrashAck>> {
    if !ack_path.exists() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(ack_path)?;
    let Some(last_nl) = bytes.iter().rposition(|&b| b == b'\n') else {
        return Ok(Vec::new());
    };
    bytes[..last_nl]
        .split(|&b| b == b'\n')
        .filter(|raw| !raw.is_empty())
        .map(|raw| Ok(serde_json::from_slice(raw)?))
        .collect()
}

fn internal_crash_writer_main(manifest_path: &Path) -> BenchResult<()> {
    let h = CrashHandles::open(manifest_path)?;
    let mut branch_ws = Vec::with_capacity(2);
    for slot in 0..2 {
        let name = format!("crash_drill_{slot}");
        let branch = BranchName::new(name.clone())?;
        let _ = h.ws.ensure_branch(&branch, None)?;
        branch_ws.push((name, h.ws.mount(&branch)?));
    }
    let mut ack_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&h.manifest.ack_path)?;

    for step in 0_usize.. {
        let (branch_name, ws) = &branch_ws[step % branch_ws.len()];
        let len = if step < 6 { 8 * 1024 } else { 128 * 1024 };
        write_file(
            &Path::new(ws.path()).join(format!("crash/step_{step:05}.dat")),
            fill_mixed_payload(
                0x4352_4153_0000_u64.wrapping_add(step as u64),
                &format!("// crash-writer step={step} branch={branch_name}\n"),
                len,
            ),
        )?;
        match h.ws.commit(ws, &format!("crash drill commit {step}"))? {
            Commit::Created(_) | Commit::Recreated { .. } => {
                let head =
                    h.ws.branch_snapshot(branch_name)?
                        .ok_or("missing crash snapshot")?;
                let ack_json = serde_json::to_string(&CrashAck {
                    branch: branch_name.clone(),
                    snapshot: head.id.to_string(),
                })?;
                ack_file.write_all(format!("{ack_json}\n").as_bytes())?;
                ack_file.sync_all()?;
            }
            Commit::Unchanged => {
                return Err(format!("unexpected unchanged commit at step {step}").into());
            }
        }
    }
    Ok(())
}

fn verify_reopened_objects(
    cas: &CasMerkleStore,
    snapshots: &BTreeSet<Digest>,
) -> (usize, usize, usize) {
    let (mut lost_commits, mut corrupt_objects, mut blobs) = (0_usize, 0_usize, BTreeSet::new());
    for snap_id in snapshots {
        match cas.cas().get_commit_object(snap_id) {
            Ok(commit) => match cas.flatten_tree(commit.tree()) {
                Ok(entries) => blobs.extend(entries.into_values().filter_map(|e| e.digest())),
                Err(_) => corrupt_objects += 1,
            },
            Err(_) => lost_commits += 1,
        }
    }
    for blob in &blobs {
        if cas.cas().stream_blob(blob, &mut std::io::sink()).is_err() {
            corrupt_objects += 1;
        }
    }
    (lost_commits, corrupt_objects, blobs.len())
}

fn verify_manifest_refs(
    h: &CrashHandles,
    mut lost_refs: usize,
) -> BenchResult<(usize, usize, usize, BTreeSet<Digest>)> {
    let mut snapshots = BTreeSet::new();
    let expected_main = Digest::parse(&h.manifest.expected_main)?;
    snapshots.insert(expected_main.clone());
    if !matches!(h.ws.main_snapshot(), Ok(Some(live)) if live.id == expected_main) {
        lost_refs += 1;
    }
    for (branch, hex) in &h.manifest.expected_branches {
        let id = Digest::parse(hex)?;
        snapshots.insert(id.clone());
        if !matches!(h.ws.branch_snapshot(branch), Ok(Some(live)) if live.id == id) {
            lost_refs += 1;
        }
    }
    for (branch, hex) in &h.manifest.expected_crash_branches {
        let acked = Digest::parse(hex)?;
        snapshots.insert(acked.clone());
        match h.ws.branch_snapshot(branch) {
            Ok(Some(live)) => {
                snapshots.insert(live.id.clone());
                if !is_snapshot_ancestor(&h.cas, &live.id, &acked).unwrap_or(false) {
                    lost_refs += 1;
                }
            }
            _ => lost_refs += 1,
        }
    }
    let (mut ack_ok, mut missing_pg_ack) = (0_usize, 0_usize);
    for hex in &h.manifest.acked_snapshots {
        let d = Digest::parse(hex)?;
        snapshots.insert(d.clone());
        if matches!(h.ledger.get_snapshot(&d), Ok(Some(_))) {
            ack_ok += 1;
        } else {
            missing_pg_ack += 1;
        }
    }
    Ok((lost_refs, ack_ok, missing_pg_ack, snapshots))
}

fn commit_post_torn_healing(
    ws_store: &D6Workspace<PgRefLedger>,
    branch_name: &str,
) -> BenchResult<String> {
    let ws = ws_store.mount(&BranchName::new(branch_name.to_string())?)?;
    let (pid, nanos) = (std::process::id(), epoch_nanos());
    let res = (|| -> BenchResult<String> {
        let seed = 0x504F_5354_544F_524E_u64
            ^ u64::from(pid)
            ^ u64::try_from(nanos & 0xFFFF_FFFF).unwrap_or(0);
        write_file(
            &Path::new(ws.path()).join(format!("crash/post_torn_heal_{pid}_{nanos:x}.dat")),
            fill_mixed_payload(
                seed,
                &format!("// post-torn heal commit pid={pid} nanos={nanos}\n"),
                4096,
            ),
        )?;
        match ws_store.commit(&ws, &format!("post-torn heal commit pid={pid}"))? {
            Commit::Created(_) | Commit::Recreated { .. } => Ok(ws_store
                .branch_snapshot(branch_name)?
                .ok_or("missing post-torn snapshot")?
                .id
                .to_string()),
            Commit::Unchanged => Err("post-torn commit returned Unchanged".into()),
        }
    })();
    let _ = ws_store.unmount(&ws);
    res
}

enum HealOutcome {
    NotHealed,
    HealedOnly,
    HealedAndCommitted,
}

struct PostTornCheck {
    branch: String,
    snap: String,
    entries_after: usize,
    heal: HealOutcome,
    pg_seq_post: u64,
    rec_post: spawn_host::ReconcileReport,
    conv_considered: usize,
    converged: bool,
}

fn run_post_torn_reconcile(
    h: &CrashHandles,
    entries_before: usize,
    pre_max_seq: u64,
    pre_rec_seq: u64,
    pg_seq_pre: u64,
) -> BenchResult<PostTornCheck> {
    let branch = h
        .manifest
        .expected_crash_branches
        .first()
        .map(|(b, _)| b.clone())
        .ok_or("crash manifest missing crash branch")?;
    let snap = commit_post_torn_healing(&h.ws, &branch)?;
    let raw_after = fs::read(h.cas.cas().refs_journal_path())?;
    let healed_disk = raw_after.ends_with(b"\n")
        && !raw_after
            .windows(TORN_JOURNAL_TAIL.len())
            .any(|w| w == TORN_JOURNAL_TAIL);
    let journal_after = h.cas.cas().read_ref_journal()?;
    let post_max_seq = journal_after.last().map_or(0, |e| e.seq);
    let committed_new =
        journal_after.len() == entries_before.saturating_add(1) && post_max_seq > pre_max_seq;
    let heal = match (healed_disk, committed_new) {
        (true, true) => HealOutcome::HealedAndCommitted,
        (true, false) => HealOutcome::HealedOnly,
        (false, _) => HealOutcome::NotHealed,
    };
    let rec_post = reconcile_refs_journal(
        &h.cas,
        h.ledger.as_ref(),
        pg_seq_pre,
        "bench:crash-verify-post-torn",
    )?;
    let pg_seq_post = h.ledger.pg.latest_ref_log_seq()?;
    let rec_conv = reconcile_refs_journal(
        &h.cas,
        h.ledger.as_ref(),
        pg_seq_post,
        "bench:crash-verify-converged",
    )?;
    let converged = rec_post.entries_considered >= 1
        && rec_post.already_applied >= 1
        && rec_post.entries_replayed == 0
        && rec_post.last_journal_seq > pre_rec_seq
        && rec_post.last_journal_seq == post_max_seq
        && rec_conv.entries_considered == 0
        && rec_conv.last_journal_seq == post_max_seq
        && rec_conv.last_ledger_seq == pg_seq_post;
    Ok(PostTornCheck {
        branch,
        snap,
        entries_after: journal_after.len(),
        heal,
        pg_seq_post,
        rec_post,
        conv_considered: rec_conv.entries_considered,
        converged,
    })
}

fn internal_crash_verify_main(manifest_path: &Path, inject_torn: bool) -> BenchResult<Value> {
    let t0 = Instant::now();
    let h = CrashHandles::open(manifest_path)?;
    let jpath = h.cas.cas().refs_journal_path();
    if inject_torn {
        let pre = fs::read(&jpath)?;
        if !pre.ends_with(b"\n") || pre.ends_with(TORN_JOURNAL_TAIL) {
            return Err(
                "expected healed \\n-terminated refs.journal before --inject-torn-tail".into(),
            );
        }
        let _ = inject_torn_journal_tail(&jpath)?;
    }
    let torn_present =
        h.manifest.torn_tail_bytes > 0 && fs::read(&jpath)?.ends_with(TORN_JOURNAL_TAIL);
    let journal = h.cas.cas().read_ref_journal()?;
    let pg_seq_pre = h.ledger.pg.latest_ref_log_seq()?;
    let rec_pre = reconcile_refs_journal(
        &h.cas,
        h.ledger.as_ref(),
        pg_seq_pre,
        "bench:crash-verify-pre",
    )?;
    let min_j = h
        .manifest
        .min_journal_entries
        .max(h.manifest.acked_snapshots.len());
    let torn_ok_pre = torn_present
        && journal.len() >= min_j
        && rec_pre.last_journal_seq > 0
        && rec_pre.last_ledger_seq >= pg_seq_pre;
    let (lost_refs, ack_ok, missing_pg_ack, snapshots) =
        verify_manifest_refs(&h, usize::from(!torn_ok_pre))?;
    let (lost_c, corrupt_objects, blobs_verified) = verify_reopened_objects(&h.cas, &snapshots);
    let lost_commits = lost_c.saturating_add(missing_pg_ack);

    let post = run_post_torn_reconcile(
        &h,
        journal.len(),
        journal.last().map_or(0, |e| e.seq),
        rec_pre.last_journal_seq,
        pg_seq_pre,
    )?;
    let healed_disk = !matches!(post.heal, HealOutcome::NotHealed);
    let torn_healed =
        torn_present && torn_ok_pre && matches!(post.heal, HealOutcome::HealedAndCommitted);
    let verified = lost_refs == 0
        && lost_commits == 0
        && corrupt_objects == 0
        && ack_ok == h.manifest.acked_snapshots.len()
        && torn_healed
        && post.converged;
    let branches_verified =
        h.manifest.expected_branches.len() + h.manifest.expected_crash_branches.len();

    Ok(json!({
        "verified": verified, "verifier_pid": std::process::id(), "inject_torn_tail": inject_torn,
        "branches_verified": branches_verified, "refs_verified": branches_verified + 1,
        "snapshots_verified": snapshots.len(), "blobs_verified": blobs_verified,
        "acknowledged_recovered": ack_ok, "journal_entries_before_commit": journal.len(),
        "journal_entries_after_commit": post.entries_after, "torn_tail_present_before_commit": torn_present,
        "torn_tail_healed_on_disk": healed_disk, "torn_tail_healed_and_committed": torn_healed,
        "post_torn_commit_reconciled": post.converged, "post_torn_commit_branch": post.branch,
        "post_torn_commit_snapshot": post.snap, "pg_latest_ref_seq_before_commit": pg_seq_pre,
        "pg_latest_ref_seq_after_commit": post.pg_seq_post,
        "reconcile_pre_entries_considered": rec_pre.entries_considered,
        "reconcile_pre_last_journal_seq": rec_pre.last_journal_seq,
        "reconcile_pre_last_ledger_seq": rec_pre.last_ledger_seq,
        "reconcile_post_entries_considered": post.rec_post.entries_considered,
        "reconcile_post_entries_replayed": post.rec_post.entries_replayed,
        "reconcile_post_already_applied": post.rec_post.already_applied,
        "reconcile_post_last_journal_seq": post.rec_post.last_journal_seq,
        "reconcile_post_last_ledger_seq": post.rec_post.last_ledger_seq,
        "reconcile_converged_entries_considered": post.conv_considered,
        "lost_commits": lost_commits, "lost_refs": lost_refs, "corrupt_objects": corrupt_objects,
        "recovery_ms": t0.elapsed().as_secs_f64() * 1000.0,
    }))
}

struct D6Driver {
    project: String,
    disk_root: PathBuf,
    cas_root: PathBuf,
    scratch_root: PathBuf,
    cas: Arc<CasMerkleStore>,
    coord_ledger: Arc<PgRefLedger>,
    coord_store: D6Workspace<PgRefLedger>,
    worker_ledgers: Vec<Arc<PgRefLedger>>,
    worker_stores: Vec<D6Workspace<PgRefLedger>>,
    pg_url: String,
    schema: String,
    oversized_ingested: bool,
    save_crash_manifest: Option<PathBuf>,
    base_main_bytes: u64,
    logical_workspace_bytes: AtomicU64,
    logical_written_bytes: AtomicU64,
    always_on: Mutex<AlwaysOnD6State>,
}

impl D6Driver {
    fn open(
        config: &Config,
        scratch: &Scratch,
        pg_pool: &[Arc<PostgresStore>],
        pg_url: String,
        schema: String,
    ) -> BenchResult<Self> {
        let project = "proj-bench".to_string();
        let (disk_root, cas_root) = (scratch.root.join("workspaces"), scratch.root.join("cas"));
        fs::create_dir_all(&disk_root)?;
        let cas = Arc::new(CasMerkleStore::open(&cas_root)?);
        let max_bytes = if config.oversized_file_bytes.is_some() || config.land_payload_bytes > 0 {
            u64::MAX
        } else {
            spawn_host::DEFAULT_MAX_FILE_BYTES
        };
        let make_ws = |ledger: Arc<PgRefLedger>| {
            let mut ws = D6Workspace::new(&project, &disk_root, cas.clone(), ledger, max_bytes);
            if let Some(t) = &config.tmpfs_root {
                ws = ws.with_l1_policy(L1TmpfsPolicy::new(t, config.tmpfs_budget_mb));
            }
            ws
        };
        let coord_ledger = Arc::new(PgRefLedger {
            pg: pg_pool[0].clone(),
        });
        let coord_store = make_ws(coord_ledger.clone());
        let base_main_bytes =
            d6_seed_initial_main(&coord_store, &coord_ledger, &cas, &project, config)?;
        let (mut worker_ledgers, mut worker_stores) = (
            Vec::with_capacity(config.concurrency),
            Vec::with_capacity(config.concurrency),
        );
        for i in 0..config.concurrency {
            let l = Arc::new(PgRefLedger {
                pg: pg_pool[i % pg_pool.len()].clone(),
            });
            worker_ledgers.push(l.clone());
            worker_stores.push(make_ws(l));
        }
        Ok(Self {
            project,
            disk_root,
            cas_root,
            scratch_root: scratch.root.clone(),
            cas,
            coord_ledger,
            coord_store,
            worker_ledgers,
            worker_stores,
            pg_url,
            schema,
            oversized_ingested: config.oversized_file_bytes.is_some(),
            save_crash_manifest: config.save_crash_manifest.clone(),
            base_main_bytes,
            logical_workspace_bytes: AtomicU64::new(0),
            logical_written_bytes: AtomicU64::new(base_main_bytes),
            always_on: Mutex::new(AlwaysOnD6State::default()),
        })
    }

    fn verify_chunked_entry(
        &self,
        flat: &BTreeMap<Vec<u8>, spawn_cas::TreeEntry>,
        rel: &[u8],
        label: &str,
        expected_size: usize,
    ) -> BenchResult<ChunkedBlob> {
        let ent = flat
            .get(rel)
            .ok_or_else(|| format!("D6 checkpoint omitted {label}"))?;
        let want = u64::try_from(expected_size)?;
        if ent.size != want {
            return Err(format!("{label} size {} != {want}", ent.size).into());
        }
        let digest = ent
            .digest()
            .ok_or_else(|| format!("{label} missing digest"))?;
        let chunks = if expected_size > CHUNK_MAX {
            if !self.cas.cas().chunk_index_path(&digest).is_file() {
                return Err(format!("{label} not FastCDC chunked").into());
            }
            let n = self.cas.cas().read_chunk_index(&digest)?.chunks.len();
            if n < 2 {
                return Err(format!("heterogeneous {label} expected >= 2 chunks, got {n}").into());
            }
            n
        } else {
            0
        };
        let projected = spawn_cas::project_blob_oid(self.cas.cas(), &digest, want)?;
        let expected_oid = if want > GIT_POINTER_THRESHOLD {
            git_blob_oid_of_bytes(&git_pointer_bytes(&digest, want))
        } else {
            let mut bytes = Vec::new();
            self.cas.cas().stream_blob(&digest, &mut bytes)?;
            git_blob_oid_of_bytes(&bytes)
        };
        if projected != expected_oid {
            return Err(format!("{label} OID {projected} != {expected_oid}").into());
        }
        Ok((digest, want, chunks))
    }

    fn verify_oversized_in_cas(
        &self,
        branch: &BranchName,
        expected_size: usize,
    ) -> BenchResult<(ChunkedBlob, ChunkedBlob)> {
        let idx = worker_index(branch.as_str());
        let head = self
            .coord_store
            .branch_snapshot(branch.as_str())?
            .ok_or("missing branch snapshot")?;
        let flat = self.cas.flatten_tree(&head.tree)?;
        let base =
            self.verify_chunked_entry(&flat, b"oversized.bin", "oversized.bin", expected_size)?;
        let rel = format!("branches/w{idx:03}/oversized_shift.bin");
        let shifted =
            self.verify_chunked_entry(&flat, rel.as_bytes(), &rel, expected_size + 383 + idx * 97)?;
        Ok((base, shifted))
    }

    fn seed_branch(&self, idx: usize, branch: &BranchName, c: &Config) -> BenchResult<WorkspaceId> {
        let store = &self.worker_stores[idx];
        let _ = store.ensure_branch(branch, None)?;
        let ws = store.mount(branch)?;
        let mut written = 0_u64;
        for f in 0..BRANCH_INIT_FILES {
            let seed =
                ((idx as u64).wrapping_add(1) << 32) ^ ((f as u64).wrapping_add(1)) ^ 0x494E_4954;
            let payload = fill_mixed_payload(
                seed,
                &format!("// branch-init worker={idx} slot={f}\n"),
                c.file_bytes,
            );
            written = written.saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
            write_file(
                &Path::new(ws.path()).join(format!("branches/w{idx:03}/init_{f}.dat")),
                payload,
            )?;
        }
        if c.oversized_file_bytes.is_some() {
            let shifted = build_shifted_oversized_payload(
                &fs::read(Path::new(ws.path()).join("oversized.bin"))?,
                idx,
            );
            written = written.saturating_add(u64::try_from(shifted.len()).unwrap_or(u64::MAX));
            write_file(
                &Path::new(ws.path()).join(format!("branches/w{idx:03}/oversized_shift.bin")),
                shifted,
            )?;
        }
        self.logical_written_bytes
            .fetch_add(written, Ordering::Relaxed);
        self.logical_workspace_bytes.fetch_add(
            self.base_main_bytes.saturating_add(written),
            Ordering::Relaxed,
        );
        if !matches!(
            store.commit(&ws, "benchmark: seed unique branch files")?,
            Commit::Created(_)
        ) {
            return Err("seeded D6 workspace produced no commit".into());
        }
        if let Some(sz) = c.oversized_file_bytes {
            let _ = self.verify_oversized_in_cas(branch, sz)?;
        }
        Ok(ws)
    }

    fn advance_main(&self, step: usize) -> BenchResult<()> {
        let main_now = self
            .coord_store
            .main_snapshot()?
            .ok_or("main snapshot missing")?;
        let (bd, blen) = self.cas.put_bytes_blob(&fill_mixed_payload(
            0x4D41_494E_0000_u64.wrapping_add(step as u64),
            &format!("// merge step {step}\n"),
            512,
        ))?;
        let next_tree = self.cas.apply_mutations(
            &main_now.tree,
            &[TreeMutation::Upsert {
                path: vec![
                    b"merge_bench".to_vec(),
                    format!("step_{step}.txt").into_bytes(),
                ],
                kind: TreeEntryKind::File,
                id: bd.as_bytes(),
                size: blen,
            }],
        )?;
        let ts_ms = 1_700_000_100_000_i64 + i64::try_from(step).unwrap_or(0) * 1_000;
        let (snap_id, oid) = publish_snapshot(
            &self.cas,
            &self.coord_ledger,
            &self.project,
            &next_tree,
            &[&main_now],
            ts_ms,
            &format!("main step {step}\n"),
        )?;
        let mission = create_mission(
            &self.coord_ledger.pg,
            "D6 benchmark gate",
            &format!("/tmp/d6-bench-merge-{step}.git"),
        )?;
        let task_id = assign_reported_task(
            &self.coord_ledger.pg,
            mission,
            "w_bench",
            "land benchmark main",
        )?;
        record_task_gated(
            &self.coord_ledger.pg,
            task_id,
            &self.project,
            &main_now.git_oid,
            &oid,
        )?;
        let _ = self.coord_store.land_main_snapshot(
            Some(&main_now.id),
            &snap_id,
            Some(task_id),
            "bench merge advance",
        )?;
        Ok(())
    }

    fn try_land_worker(
        &self,
        w: &WorkerState,
        task_id: i64,
        attempt: usize,
    ) -> BenchResult<Option<(Duration, u64)>> {
        let (store, ledger) = (&self.worker_stores[w.idx], &self.worker_ledgers[w.idx]);
        let t0 = Instant::now();
        let main_now = store.main_snapshot()?.ok_or("main missing before land")?;
        let branch_head = store
            .branch_snapshot(w.branch.as_str())?
            .ok_or("branch missing before land")?;
        let (_base, merge) = merge_snapshots(&self.cas, &main_now.id, &branch_head.id, None)?;
        if !merge.conflicts.is_empty() {
            return Err(format!(
                "unexpected {} conflicts merging {}",
                merge.conflicts.len(),
                w.branch
            )
            .into());
        }
        let ts_ms = 1_700_000_500_000_i64
            + i64::try_from(w.idx).unwrap_or(0) * 1_000
            + i64::try_from(attempt).unwrap_or(0);
        let (snap_id, oid) = publish_snapshot(
            &self.cas,
            ledger,
            &self.project,
            &merge.tree,
            &[&main_now, &branch_head],
            ts_ms,
            &format!("land branch {}\n", w.branch),
        )?;
        record_task_gated(&ledger.pg, task_id, &self.project, &main_now.git_oid, &oid)?;
        match store.land_main_snapshot(Some(&main_now.id), &snap_id, Some(task_id), "bench land") {
            Ok(seq) => {
                let dur = t0.elapsed();
                let jlen = u64::try_from(
                    serde_json::to_string(&spawn_cas::JournalEntry {
                        seq,
                        project: self.project.clone(),
                        name: "main".into(),
                        kind: "main".into(),
                        old_snapshot: Some(main_now.id.clone()),
                        new_snapshot: snap_id.clone(),
                        git_oid: oid,
                        at_ms: ts_ms,
                    })?
                    .len()
                        + 1,
                )
                .unwrap_or(0);
                Ok(Some((
                    dur,
                    measure_landing_closure_bytes(
                        &self.cas,
                        &main_now.tree,
                        &merge.tree,
                        &snap_id,
                        jlen,
                    )?,
                )))
            }
            Err(err) if err.to_string().contains("CAS mismatch") => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn prepare_land_deliverables(
        &self,
        c: &Config,
        workers: &[WorkerState],
    ) -> BenchResult<Vec<(String, Digest, i64)>> {
        let mission = create_mission(
            &self.coord_ledger.pg,
            "D6 benchmark concurrent land",
            "/tmp/d6-bench-land.git",
        )?;
        let mut prepared = Vec::with_capacity(workers.len());
        for w in workers {
            let rel = format!("branches/w{:03}/deliverable.bin", w.idx);
            let payload = fill_mixed_payload(
                0x4445_4C49_u64 ^ ((w.idx as u64).wrapping_add(1)),
                &format!("// deliverable branch={} worker={}\n", w.branch, w.idx),
                c.land_payload_bytes,
            );
            self.logical_written_bytes.fetch_add(
                u64::try_from(payload.len()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            write_file(&Path::new(w.workspace.path()).join(&rel), payload)?;
            let store = &self.worker_stores[w.idx];
            if !matches!(
                store.commit(&w.workspace, &format!("deliverable for {}", w.branch))?,
                Commit::Created(_)
            ) {
                return Err(format!("deliverable commit on {} did not create", w.branch).into());
            }
            let head = store
                .branch_snapshot(w.branch.as_str())?
                .ok_or("missing deliverable head")?;
            let digest = self
                .cas
                .flatten_tree(&head.tree)?
                .get(rel.as_bytes())
                .and_then(spawn_cas::TreeEntry::digest)
                .ok_or_else(|| format!("deliverable {rel} missing in branch tree"))?;
            let tid = assign_reported_task(
                &self.coord_ledger.pg,
                mission,
                &format!("w_bench_{}", w.idx),
                &format!("land benchmark branch {}", w.branch),
            )?;
            prepared.push((rel, digest, tid));
        }
        Ok(prepared)
    }

    fn run_land_phase(&self, c: &Config, workers: &mut [WorkerState]) -> BenchResult<()> {
        let prepared = self.prepare_land_deliverables(c, workers)?;
        let max_attempts = workers.len().saturating_mul(12).max(32);
        let results: Mutex<Vec<(u64, usize)>> = Mutex::new(Vec::with_capacity(workers.len()));
        run_parallel_workers(workers, |w| {
            let tid = prepared[w.idx].2;
            for attempt in 0..max_attempts {
                if let Some((dur, delta)) = self.try_land_worker(w, tid, attempt)? {
                    w.samples.push("land_main", dur);
                    lock_unpoison(&results).push((delta, attempt));
                    return Ok(());
                }
                let ms = u64::try_from((w.idx % 4) + 1).unwrap_or(1)
                    * u64::try_from((attempt + 1).min(4)).unwrap_or(1)
                    * 2;
                std::thread::sleep(Duration::from_millis(ms));
            }
            Err(format!(
                "branch {} exceeded {max_attempts} CAS land retries",
                w.branch
            )
            .into())
        })?;

        let final_main = self
            .coord_store
            .main_snapshot()?
            .ok_or("main missing after land")?;
        let final_flat = self.cas.flatten_tree(&final_main.tree)?;
        for (rel, expected, _) in &prepared {
            let actual = final_flat
                .get(rel.as_bytes())
                .and_then(spawn_cas::TreeEntry::digest)
                .ok_or_else(|| format!("landed main missing deliverable {rel}"))?;
            if actual != *expected {
                return Err(format!("deliverable {rel} mismatch: {actual} != {expected}").into());
            }
        }
        let items = results
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut g = lock_unpoison(&self.always_on);
        g.land_deltas = items.iter().map(|(d, _)| *d).collect();
        g.land_cas_retries = items.iter().map(|(_, r)| *r).sum();
        g.merged_files_verified = prepared.len();
        Ok(())
    }

    fn spawn_kill_crash_writer(
        exe: &Path,
        manifest_path: &Path,
        ack_path: &Path,
        pg_url: &str,
    ) -> BenchResult<(u32, Vec<CrashAck>)> {
        let mut writer = Command::new(exe)
            .args(["--internal-crash-writer"])
            .arg(manifest_path)
            .env("SPAWN_BENCH_DATABASE_URL", pg_url)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let killed_pid = writer.id();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = writer.try_wait()? {
                let mut err_buf = String::new();
                if let Some(mut se) = writer.stderr.take() {
                    let _ = se.read_to_string(&mut err_buf);
                }
                return Err(
                    format!("crash writer exited early ({status}): {}", err_buf.trim()).into(),
                );
            }
            if read_complete_crash_acks(ack_path)?.len() >= 6 {
                break;
            }
            if Instant::now() >= deadline {
                let _ = writer.kill();
                let _ = writer.wait();
                return Err("timed out waiting for 6 committed acks".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        writer.kill()?;
        let status = writer.wait()?;
        if status.signal() != Some(9) {
            return Err(format!("crash writer did not exit via SIGKILL: {status}").into());
        }
        let acks = read_complete_crash_acks(ack_path)?;
        if acks.len() < 6 {
            return Err(format!("lost acked commits before SIGKILL: got {}", acks.len()).into());
        }
        Ok((killed_pid, acks))
    }

    fn run_crash_restart_drill(&self, workers: &[WorkerState]) -> BenchResult<()> {
        let (manifest_path, ack_path) = (
            self.scratch_root.join("crash-manifest.json"),
            self.scratch_root.join("crash-acks.jsonl"),
        );
        let _ = fs::remove_file(&ack_path);
        let expected_main = self
            .coord_store
            .main_snapshot()?
            .ok_or("main missing before crash drill")?;
        let mut expected_branches = Vec::with_capacity(workers.len());
        for w in workers {
            let head = self
                .coord_store
                .branch_snapshot(w.branch.as_str())?
                .ok_or("branch missing")?;
            expected_branches.push((w.branch.as_str().to_string(), head.id.to_string()));
        }
        let pre_j = self.cas.cas().read_ref_journal()?.len();
        let mut manifest = CrashManifest {
            project: self.project.clone(),
            schema: self.schema.clone(),
            cas_root: self.cas_root.clone(),
            disk_root: self.disk_root.clone(),
            ack_path: ack_path.clone(),
            expected_main: expected_main.id.to_string(),
            expected_branches,
            expected_crash_branches: Vec::new(),
            acked_snapshots: Vec::new(),
            min_journal_entries: pre_j,
            torn_tail_bytes: 0,
        };
        write_file(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;

        let exe = env::current_exe()?;
        let (killed_pid, acks) =
            Self::spawn_kill_crash_writer(&exe, &manifest_path, &ack_path, &self.pg_url)?;
        let (mut by_branch, mut ack_set) = (BTreeMap::new(), BTreeSet::new());
        for ack in &acks {
            by_branch.insert(ack.branch.clone(), ack.snapshot.clone());
            ack_set.insert(ack.snapshot.clone());
        }
        manifest.expected_crash_branches = by_branch.into_iter().collect();
        manifest.acked_snapshots = ack_set.into_iter().collect();
        manifest.min_journal_entries = pre_j.saturating_add(acks.len());
        manifest.torn_tail_bytes = inject_torn_journal_tail(&self.cas.cas().refs_journal_path())?;
        let mbytes = serde_json::to_vec_pretty(&manifest)?;
        write_file(&manifest_path, &mbytes)?;
        if let Some(save_path) = &self.save_crash_manifest {
            write_file(save_path, &mbytes)?;
        }

        let ver = Command::new(&exe)
            .args(["--internal-crash-verify"])
            .arg(&manifest_path)
            .env("SPAWN_BENCH_DATABASE_URL", &self.pg_url)
            .output()?;
        if !ver.status.success() {
            return Err(format!(
                "verifier failed ({}): stderr={}; stdout={}",
                ver.status,
                String::from_utf8_lossy(&ver.stderr).trim(),
                String::from_utf8_lossy(&ver.stdout).trim()
            )
            .into());
        }
        let mut report: Value = serde_json::from_slice(&ver.stdout)?;
        let vpid = report["verifier_pid"].as_u64().unwrap_or(0);
        if vpid == 0 || vpid == u64::from(std::process::id()) || vpid == u64::from(killed_pid) {
            return Err(format!("invalid verifier_pid={vpid}").into());
        }
        if let Value::Object(map) = &mut report {
            map.insert("sigkill_executed".into(), json!(true));
            map.insert("killed_child_pid".into(), json!(killed_pid));
            map.insert("exit_signal".into(), json!(9));
            map.insert(
                "committed_before_kill".into(),
                json!(manifest.acked_snapshots.len()),
            );
        }
        let ok = report["verified"].as_bool() == Some(true);
        lock_unpoison(&self.always_on).crash_drill = Some(report.clone());
        if !ok {
            return Err(format!("crash-restart drill failed verification: {report}").into());
        }
        Ok(())
    }

    fn verify_final(&self, branches: &[BranchName], c: &Config) -> BenchResult<()> {
        let (mut unique_chunked, mut total_chunks, mut shifted) =
            (BTreeSet::new(), 0_usize, Vec::with_capacity(branches.len()));
        for b in branches {
            if let Some(sz) = c.oversized_file_bytes {
                let (base, sh) = self.verify_oversized_in_cas(b, sz)?;
                if base.2 > 0 && unique_chunked.insert(base.0) {
                    total_chunks = total_chunks.saturating_add(base.2);
                }
                if sh.2 > 0 {
                    if unique_chunked.insert(sh.0.clone()) {
                        total_chunks = total_chunks.saturating_add(sh.2);
                    }
                    shifted.push((sh.0, sh.1));
                }
            }
            let head = self
                .coord_store
                .branch_snapshot(b.as_str())?
                .ok_or("missing branch head")?;
            if !self.cas.cas().has(&head.id) {
                return Err(format!("snapshot {} missing in CAS", head.id).into());
            }
        }
        if self.cas.cas().read_ref_journal()?.is_empty() {
            return Err("refs.journal is empty after D6 benchmark".into());
        }
        let (mut cdc_seen, mut fixed) = (
            BTreeSet::new(),
            FixedBlockHasher {
                buf: Vec::with_capacity(CHUNK_AVG),
                unique: BTreeMap::new(),
            },
        );
        let (mut sh_logical, mut cdc_unique) = (0_u64, 0_u64);
        for (digest, len) in &shifted {
            if !self.cas.cas().chunk_index_path(digest).is_file() {
                return Err(format!("shifted file {digest} missing chunk-index").into());
            }
            sh_logical = sh_logical.saturating_add(*len);
            cdc_unique = cdc_unique.saturating_add(cas_blob_disk_bytes(
                self.cas.cas(),
                digest,
                &mut cdc_seen,
            )?);
            if self.cas.cas().stream_blob(digest, &mut fixed)? != *len {
                return Err(format!("shifted blob {digest} streamed len != {len}").into());
            }
            fixed.flush_block();
        }
        let fixed_unique: u64 = fixed.unique.values().copied().sum();
        let mut g = lock_unpoison(&self.always_on);
        g.fastcdc_chunked_files = unique_chunked.len();
        g.fastcdc_chunks_count = total_chunks;
        g.cdc_shifted_files = shifted.len();
        g.cdc_shifted_logical_bytes = sh_logical;
        g.cdc_unique_stored_bytes = cdc_unique;
        g.cdc_fixed_block_unique_bytes = fixed_unique;
        g.cdc_dedup_ratio = if shifted.is_empty() {
            0.0
        } else {
            u64_to_f64(sh_logical) / u64_to_f64(cdc_unique.max(1))
        };
        g.cdc_fixed_block_dedup_ratio = if shifted.is_empty() {
            0.0
        } else {
            u64_to_f64(sh_logical) / u64_to_f64(fixed_unique.max(1))
        };
        Ok(())
    }

    fn disk_json(&self, scratch: &Scratch, active_paths: &[PathBuf]) -> BenchResult<Value> {
        let cas_s = walk_dir_stats(&self.cas_root, false)?;
        let layer0_s = walk_dir_stats(&self.disk_root.join(".d6/layers"), false)?;
        let ws_root_s = walk_dir_stats(&self.disk_root, false)?;
        let l1_s = match &scratch.tmpfs_root {
            Some(p) => walk_dir_stats(p, false)?,
            None => DirStats::default(),
        };
        let tr_s = walk_dir_stats(&scratch.root.join(".transcripts"), false)?;
        let mut active_ws = DirStats::default();
        for p in active_paths {
            let s = walk_dir_stats(p, false)?;
            active_ws.bytes = active_ws.bytes.saturating_add(s.bytes);
            active_ws.files = active_ws.files.saturating_add(s.files);
        }
        let total = cas_s
            .bytes
            .saturating_add(ws_root_s.bytes)
            .saturating_add(l1_s.bytes)
            .saturating_add(tr_s.bytes);
        let ws_logical = self.logical_workspace_bytes.load(Ordering::Relaxed);
        Ok(json!({
            "repository": DirStats::default().to_json(), "workspace": active_ws.to_json(),
            "workspaces_root": ws_root_s.to_json(), "cas": cas_s.to_json(),
            "layer0": layer0_s.to_json(), "l1_tmpfs": l1_s.to_json(),
            "transcripts": tr_s.to_json(), "total_bytes": total,
            "logical_workspace_bytes": ws_logical,
            "disk_amplification_ratio": u64_to_f64(total) / u64_to_f64(ws_logical.max(1)),
        }))
    }

    fn always_on_json(&self, c: &Config, written_logical: u64) -> BenchResult<Option<Value>> {
        if !c.land_branches && !c.crash_restart_drill {
            return Ok(None);
        }
        let objs = walk_dir_stats(&self.cas_root.join("objects"), true)?.bytes;
        let idxs_dir = self.cas_root.join("chunk-index");
        let idxs = if idxs_dir.exists() {
            walk_dir_stats(&idxs_dir, true)?.bytes
        } else {
            0
        };
        let cas_bytes = objs.saturating_add(idxs);
        if written_logical > 0 && cas_bytes == 0 {
            return Err("cas_payload_bytes measured 0 after non-empty D6 workload".into());
        }
        let g = lock_unpoison(&self.always_on);
        let landings = g.land_deltas.len();
        let total_delta: u64 = g.land_deltas.iter().copied().sum();
        let max_delta = g.land_deltas.iter().copied().max().unwrap_or(0);
        let expected_landings = if c.land_branches { c.concurrency } else { 0 };
        let slo_passed = expected_landings > 0
            && landings == expected_landings
            && g.merged_files_verified == expected_landings
            && max_delta > 0
            && max_delta < LAND_DELTA_SLO_BYTES;
        let cdc_slo = c.concurrency > 0
            && g.cdc_shifted_files == c.concurrency
            && g.cdc_shifted_logical_bytes > 0
            && g.cdc_unique_stored_bytes > 0
            && g.cdc_fixed_block_unique_bytes > 0
            && g.cdc_dedup_ratio >= CDC_DEDUP_MIN_RATIO
            && g.cdc_fixed_block_dedup_ratio > 0.0
            && g.cdc_fixed_block_dedup_ratio < CDC_FIXED_BLOCK_MAX_RATIO;
        Ok(Some(json!({
            "expected_landings": expected_landings, "landings_completed": landings,
            "land_cas_retries": g.land_cas_retries, "merged_files_verified": g.merged_files_verified,
            "bytes_per_landing": if landings == 0 { 0.0 } else { u64_to_f64(total_delta) / u64_to_f64(u64::try_from(landings).unwrap_or(1)) },
            "max_bytes_per_landing": max_delta, "total_land_delta_bytes": total_delta,
            "slo_bytes_per_landing_limit": LAND_DELTA_SLO_BYTES, "slo_bytes_per_landing_passed": slo_passed,
            "logical_written_bytes": written_logical, "cas_stored_bytes": cas_bytes,
            "dedup_ratio": u64_to_f64(written_logical) / u64_to_f64(cas_bytes.max(1)),
            "cdc_shifted_files": g.cdc_shifted_files, "cdc_shifted_logical_bytes": g.cdc_shifted_logical_bytes,
            "cdc_unique_stored_bytes": g.cdc_unique_stored_bytes, "cdc_fixed_block_unique_bytes": g.cdc_fixed_block_unique_bytes,
            "cdc_dedup_ratio": g.cdc_dedup_ratio, "cdc_fixed_block_dedup_ratio": g.cdc_fixed_block_dedup_ratio,
            "slo_cdc_dedup_passed": cdc_slo, "fastcdc_chunked_files": g.fastcdc_chunked_files,
            "fastcdc_chunks_count": g.fastcdc_chunks_count, "crash_restart_drill": g.crash_drill,
        })))
    }
}

fn worker_index(branch: &str) -> usize {
    branch
        .rsplit('_')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn run_worker_cycles(drv: &D6Driver, c: &Config, w: &mut WorkerState) -> BenchResult<()> {
    let total = c
        .warmup
        .checked_add(c.iterations)
        .ok_or("warmup plus iterations overflow")?;
    let progress_every = (c.iterations / 10).max(1);
    let store = &drv.worker_stores[w.idx];
    for cycle in 0..total {
        let measured = cycle >= c.warmup;
        let t_cycle = Instant::now();
        let bytes = edit_workspace(Path::new(w.workspace.path()), c, w.idx, cycle)?;
        drv.logical_written_bytes
            .fetch_add(bytes, Ordering::Relaxed);

        let t0 = Instant::now();
        let committed = store.commit(&w.workspace, &format!("benchmark: cycle {cycle}"))?;
        let ck_dur = t0.elapsed();
        if !matches!(committed, Commit::Created(_)) {
            return Err(format!("cycle {cycle}: checkpoint returned {committed:?}").into());
        }
        if let Some(sz) = c.oversized_file_bytes {
            let _ = drv.verify_oversized_in_cas(&w.branch, sz)?;
        }
        if measured {
            w.samples.push("checkpoint_changed", ck_dur);
        }

        let t1 = Instant::now();
        let noop = store.commit(&w.workspace, "benchmark: unchanged")?;
        let noop_dur = t1.elapsed();
        if !matches!(noop, Commit::Unchanged) {
            return Err(format!("cycle {cycle}: noop checkpoint returned {noop:?}").into());
        }
        if let Some(sz) = c.oversized_file_bytes {
            let _ = drv.verify_oversized_in_cas(&w.branch, sz)?;
        }
        if measured {
            w.samples.push("checkpoint_noop", noop_dur);
        }
        w.append_transcript(measured)?;
        w.database_cycle(cycle, measured)?;
        if c.remount_every > 0 && (cycle + 1).is_multiple_of(c.remount_every) {
            let tu = Instant::now();
            store.unmount(&w.workspace)?;
            let u_dur = tu.elapsed();
            let tm = Instant::now();
            w.workspace = store.mount(&w.branch)?;
            let m_dur = tm.elapsed();
            if measured {
                w.samples.push("unmount", u_dur);
                w.samples.push("mount", m_dur);
            }
        }
        if measured {
            w.cycle_times.push(t_cycle.elapsed().as_secs_f64() * 1000.0);
            let done = cycle - c.warmup + 1;
            if done.is_multiple_of(progress_every)
                && (w.branch.as_str().ends_with("benchmark") || w.branch.as_str().ends_with("_0"))
            {
                eprintln!("storage benchmark: {done}/{} measured cycles", c.iterations);
            }
        }
    }
    Ok(())
}

#[allow(clippy::disallowed_methods)]
fn bench_connect() -> ConnectOptions {
    ConnectOptions {
        passfile: resolve_passfile_path(
            env::var_os("PGPASSFILE").as_deref(),
            env::var_os("HOME").as_deref(),
        ),
        statement_timeout: None,
    }
}

fn run_parallel_workers(
    workers: &mut [WorkerState],
    f: impl Fn(&mut WorkerState) -> BenchResult<()> + Sync,
) -> BenchResult<()> {
    let bar = Arc::new(Barrier::new(workers.len()));
    std::thread::scope(|scope| {
        let handles: Vec<_> = workers
            .iter_mut()
            .map(|w| {
                let b = bar.clone();
                let f_ref = &f;
                scope.spawn(move || {
                    b.wait();
                    f_ref(w)
                })
            })
            .collect();
        for h in handles {
            h.join().map_err(|_| "benchmark worker panicked")??;
        }
        Ok(())
    })
}

fn build_report(
    drv: &D6Driver,
    c: &Config,
    scratch: &Scratch,
    workers: &[WorkerState],
    wall_ms: f64,
) -> BenchResult<Value> {
    let (mut branches, mut active_paths, mut samples, mut all_cycles) = (
        Vec::with_capacity(workers.len()),
        Vec::with_capacity(workers.len()),
        Samples::default(),
        Vec::with_capacity(c.concurrency * c.iterations),
    );
    let (mut transcript_bytes, mut last_db_event) = (0_u64, None::<i64>);
    for w in workers {
        w.verify_transcript()?;
        branches.push(w.branch.clone());
        active_paths.push(PathBuf::from(w.workspace.path()));
        samples.merge_from(w.samples.clone());
        all_cycles.extend_from_slice(&w.cycle_times);
        transcript_bytes = transcript_bytes.saturating_add(w.transcript_offset);
        if let Some(ev) = w.last_database_event {
            last_db_event = Some(last_db_event.map_or(ev, |cur| cur.max(ev)));
        }
    }
    drv.verify_final(&branches, c)?;

    let mut operations = samples.report()?;
    operations["cycle"] = summary(&all_cycles)?;
    let cycle_secs = all_cycles.iter().sum::<f64>() / 1000.0;
    let total_measured = c.concurrency.saturating_mul(c.iterations);
    let written_logical = drv.logical_written_bytes.load(Ordering::Relaxed);
    let l1_reserved = drv.worker_stores.iter().fold(0_u64, |acc, s| {
        acc.saturating_add(s.l1_total_reserved_bytes())
    });

    let mut cfg_json = json!({
        "iterations": c.iterations, "warmup": c.warmup, "files": c.files,
        "file_bytes": c.file_bytes, "edits": c.edits, "transcript_bytes": c.transcript_bytes,
        "oversized_file_bytes": c.oversized_file_bytes, "recreate_every": c.recreate_every,
        "remount_every": c.remount_every, "database": true, "backend": "d6", "concurrency": c.concurrency,
    });
    if c.tmpfs_root.is_some() {
        cfg_json["tmpfs_budget_mb"] = json!(c.tmpfs_budget_mb);
    }
    if c.pg_pool_size > 0 {
        cfg_json["pg_pool_size"] = json!(c.pg_pool_size);
    }
    if c.land_branches {
        cfg_json["land_branches"] = json!(true);
        cfg_json["land_payload_bytes"] = json!(c.land_payload_bytes);
    }
    if c.crash_restart_drill {
        cfg_json["crash_restart_drill"] = json!(true);
    }

    let mut report = json!({
        "schema_version": 1, "benchmark": "spawn-storage",
        "created_at_ms": u64::try_from(epoch_nanos() / 1_000_000)?,
        "config": cfg_json,
        "environment": {
            "backend": "d6", "concurrency": c.concurrency,
            "pg_pool_size": (c.pg_pool_size > 0).then_some(c.pg_pool_size),
            "tmpfs_root": c.tmpfs_root,
            "tmpfs_budget_mb": c.tmpfs_root.as_ref().map(|_| c.tmpfs_budget_mb),
            "git_version": git_version(), "spawn_source_revision": c.source_revision.as_deref(),
            "benchmark_binary_sha256": binary_sha256()?, "scratch_root": &scratch.root,
        },
        "operations": operations,
        "totals": {
            "wall_ms": wall_ms,
            "measured_cycles_per_second": sample_count(total_measured)? / cycle_secs.max(1e-6),
            "aggregate_cycles_per_second": (sample_count(c.iterations)? * f64::from(u32::try_from(c.concurrency).unwrap_or(1))) / (wall_ms / 1000.0).max(1e-6),
            "total_measured_cycles": total_measured, "transcript_bytes_verified": transcript_bytes,
            "last_database_event": last_db_event, "integrity": "passed",
            "oversized_ingested": drv.oversized_ingested, "oversized_chunked": drv.oversized_ingested,
            "l1_reserved_bytes": l1_reserved,
        },
        "disk": drv.disk_json(scratch, &active_paths)?,
        "scratch_kept": c.cleanup == ScratchCleanup::Keep,
    });
    if let Some(always_on) = drv.always_on_json(c, written_logical)? {
        report["always_on_d6"] = always_on;
    }
    Ok(report)
}

#[allow(clippy::disallowed_methods)]
fn run(c: &Config) -> BenchResult<Value> {
    static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);
    let url = env::var("SPAWN_BENCH_DATABASE_URL")?;
    let schema = format!(
        "spawn_storage_benchmark_{}_{:x}_{}",
        std::process::id(),
        epoch_nanos(),
        NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
    );
    let scratch = Scratch::new(
        c.root.clone(),
        c.tmpfs_root.clone(),
        c.cleanup == ScratchCleanup::Keep,
    )?;
    let archive_root = scratch.root.join(".transcripts");
    fs::create_dir_all(&archive_root)?;

    let pool_n = if c.pg_pool_size > 0 {
        c.pg_pool_size
    } else {
        c.concurrency.max(1)
    };
    let first = PostgresStore::connect_in_schema_with_options(&url, &schema, &bench_connect())?;
    let mut pg_pool = Vec::with_capacity(pool_n);
    for _ in 1..pool_n {
        pg_pool.push(Arc::new(first.new_connection()?));
    }
    pg_pool.insert(0, Arc::new(first));

    let drv = D6Driver::open(c, &scratch, &pg_pool, url, schema)?;
    let mut workers = Vec::with_capacity(c.concurrency);
    for idx in 0..c.concurrency {
        let name = if c.concurrency == 1 {
            "agent_storage_benchmark".to_string()
        } else {
            format!("agent_storage_benchmark_{idx}")
        };
        let branch = BranchName::new(name)?;
        let ws = drv.seed_branch(idx, &branch, c)?;
        workers.push(WorkerState::new(
            idx,
            c,
            &archive_root,
            branch,
            ws,
            Some(pg_pool[idx % pg_pool.len()].clone()),
        )?);
    }

    let wall = Instant::now();
    run_parallel_workers(&mut workers, |w| run_worker_cycles(&drv, c, w))?;
    for step in 0..(c.iterations / 10).clamp(2, 6) {
        drv.advance_main(step)?;
        run_parallel_workers(&mut workers, |w| {
            let t0 = Instant::now();
            let res = drv.worker_stores[w.idx].merge_base(&w.workspace)?;
            let dur = t0.elapsed();
            if !matches!(res, BaseMerge::Merged { .. }) {
                return Err(format!("merge_bench step {step} returned {res:?}").into());
            }
            w.samples.push("merge_base", dur);
            Ok(())
        })?;
    }
    if c.land_branches {
        drv.run_land_phase(c, &mut workers)?;
    }
    if c.crash_restart_drill {
        drv.run_crash_restart_drill(&workers)?;
    }
    build_report(
        &drv,
        c,
        &scratch,
        &workers,
        wall.elapsed().as_secs_f64() * 1000.0,
    )
}

fn main() {
    let mut raw = env::args().skip(1);
    match raw.next().as_deref() {
        Some("--internal-crash-writer") => {
            let Some(p) = raw.next() else {
                eprintln!("--internal-crash-writer requires a manifest path");
                std::process::exit(2);
            };
            if let Err(err) = internal_crash_writer_main(Path::new(&p)) {
                eprintln!("storage benchmark internal-crash-writer: {err}");
                std::process::exit(1);
            }
            return;
        }
        Some("--internal-crash-verify") => {
            let mut arg = raw.next();
            let inject_torn = arg.as_deref() == Some("--inject-torn-tail");
            if inject_torn {
                arg = raw.next();
            }
            let Some(p) = arg else {
                eprintln!("--internal-crash-verify requires a manifest path");
                std::process::exit(2);
            };
            match internal_crash_verify_main(Path::new(&p), inject_torn) {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string(&report).expect("JSON verifier report")
                    );
                    let _ = std::io::stdout().flush();
                    if report["verified"].as_bool() != Some(true) {
                        std::process::exit(1);
                    }
                }
                Err(err) => {
                    eprintln!("storage benchmark internal-crash-verify: {err}");
                    std::process::exit(1);
                }
            }
            return;
        }
        _ => {}
    }

    match parse_config() {
        Ok(None) => print!("{USAGE}"),
        Ok(Some(c)) => match run(&c) {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("JSON report")
                );
                let _ = std::io::stdout().flush();
            }
            Err(err) => {
                eprintln!("storage benchmark: {err}");
                std::process::exit(1);
            }
        },
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    }
}

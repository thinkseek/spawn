//! `spawn ops maintenance [--dry-run]`: hourly cleanup & test catalog vacuum.

use std::collections::BTreeSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, process::Command};

use crate::config::env_value;
use crate::gc::collect_digests_from_text;

use super::{env_path, home, ls, nm};

const CATALOGS: &str = "pg_catalog.pg_class, pg_catalog.pg_attribute, pg_catalog.pg_type, pg_catalog.pg_depend, pg_catalog.pg_index";
const OTHERS_SQL: &str = "select count(*) from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid() and usename is not null and coalesce(backend_type, 'client backend') = 'client backend'";

fn owned(p: &Path, uid: u32, dir: bool) -> bool {
    let ok = |m: fs::Metadata| !m.file_type().is_symlink() && m.uid() == uid && m.is_dir() == dir;
    fs::symlink_metadata(p).is_ok_and(ok)
}

fn older(p: &Path, age: Duration) -> bool {
    let mt = fs::symlink_metadata(p).and_then(|m| m.modified());
    mt.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d > age))
}

fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn env_u64(var: &str, def: u64) -> u64 {
    env_value(var).and_then(|v| v.parse().ok()).unwrap_or(def)
}

fn gate_owner_alive(dir: &Path) -> Option<bool> {
    let owner = dir.join(".gate-owner");
    let meta = fs::symlink_metadata(&owner).ok()?;
    let ok = !meta.file_type().is_symlink() && meta.is_file();
    let raw = ok.then(|| fs::read_to_string(&owner).ok())??;
    let parts: Vec<_> = raw.split_whitespace().collect();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let ns = fs::read_link("/proc/self/ns/pid").ok()?;
    let [pid, start, boot_id, ns_id] = parts.as_slice() else {
        return None;
    };
    if !pid.bytes().all(|ch| ch.is_ascii_digit()) || *ns_id != ns.to_string_lossy() {
        return None;
    }
    if *boot_id != boot.trim() {
        return Some(false);
    }
    let st = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(st.rsplit_once(") ")?.1.split_whitespace().nth(19) == Some(*start))
}

pub(super) fn dir_in_use_in_proc(dir: &Path, proc_root: &Path) -> bool {
    let Ok(phys) = fs::canonicalize(dir) else {
        return true;
    };
    if fs::read_link(proc_root.join(format!("{}/cwd", std::process::id()))).is_err() {
        return true;
    }
    let hit = |p: PathBuf| fs::read_link(p).is_ok_and(|t| t == phys || t.starts_with(&phys));
    let used = |e: PathBuf| {
        let dig = nm(&e).bytes().all(|b| b.is_ascii_digit());
        dig && (hit(e.join("cwd")) || hit(e.join("root")) || ls(&e.join("fd")).into_iter().any(hit))
    };
    ls(proc_root).into_iter().any(used)
}

/// Recursively add owner rwx/rw permissions without ever touching symlinks.
pub(super) fn chmod_u_rwx_no_symlinks(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let mode = meta.permissions().mode() | if meta.is_dir() { 0o700 } else { 0o600 };
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    if meta.is_dir() {
        for sub in ls(path) {
            chmod_u_rwx_no_symlinks(&sub);
        }
    }
}

pub(super) fn prune_dumps(dir: &Path, keep: usize, dry: bool) -> Result<usize, String> {
    let is_dump = |p: &PathBuf| {
        let b = nm(p).as_bytes();
        let d = b.len() == 26 && b.starts_with(b"spawn-") && b.ends_with(b".dump");
        let n = d && b[14] == b'-' && b[6..14].iter().all(u8::is_ascii_digit);
        let t = n && b[15..21].iter().all(u8::is_ascii_digit);
        t && fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
    };
    let mut dumps: Vec<_> = ls(dir).into_iter().filter(is_dump).collect();
    dumps.truncate(dumps.len().saturating_sub(keep));
    if dry {
        return Ok(0);
    }
    for d in &dumps {
        fs::remove_file(d).map_err(|e| e.to_string())?;
    }
    Ok(dumps.len())
}

pub(super) fn safe_remove_workspace_dir(
    root: &Path,
    target: &Path,
    dry: bool,
) -> Result<bool, String> {
    let dir_ok = |m: fs::Metadata| !m.file_type().is_symlink() && m.is_dir();
    if !fs::symlink_metadata(target).is_ok_and(dir_ok) {
        return Err("symlink/non-dir".into());
    }
    let r = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let t = fs::canonicalize(target).map_err(|e| e.to_string())?;
    if r == Path::new("/") || t.parent() != Some(r.as_path()) {
        return Err("parent escape".into());
    }
    let name = nm(&t);
    let ok = name.starts_with("ws-archive-")
        || name.starts_with("ws-")
        || name.starts_with("agent_worker_");
    if !ok || name == "agent_supervisor" || name.starts_with("agent_resident_") {
        return Err(format!("refused: {name}"));
    }
    if dry {
        return Ok(false);
    }
    chmod_u_rwx_no_symlinks(&t);
    fs::remove_dir_all(&t).map_err(|e| e.to_string())?;
    Ok(true)
}

fn pg_port_db(url: &str) -> Option<(&str, &str)> {
    let u = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))?;
    let (auth, path) = u.split_once('/')?;
    let db = path.split('?').next()?.trim();
    let hp = auth.rsplit_once('@').map_or(auth, |(_, x)| x);
    let port = match hp.rsplit_once(':') {
        Some((_, p)) if p.bytes().all(|b| b.is_ascii_digit()) => p,
        _ => "5432",
    };
    (!db.is_empty()).then_some((port, db))
}

pub(super) fn psql_command(url: &str, sql: &str) -> Result<Command, String> {
    let pg = crate::backup::parse_pg_url(url).map_err(|_| "invalid postgres URL".to_string())?;
    let mut cmd = Command::new("psql");
    cmd.args(["-X", "-qtA", "-v", "ON_ERROR_STOP=1", "-c", sql]);
    cmd.env("PGOPTIONS", "-c lock_timeout=60s");
    cmd.env("PGCONNECT_TIMEOUT", "20");
    cmd.env(
        "PGPORT",
        if pg.port.is_empty() {
            "5432"
        } else {
            pg.port.as_str()
        },
    );
    if !pg.host.is_empty() {
        cmd.env("PGHOST", &pg.host);
    }
    if !pg.user.is_empty() {
        cmd.env("PGUSER", &pg.user);
    }
    if pg.password.is_empty() {
        cmd.env_remove("PGPASSWORD");
    } else {
        cmd.env("PGPASSWORD", &pg.password);
    }
    if !pg.database.is_empty() {
        cmd.env("PGDATABASE", &pg.database);
    }
    Ok(cmd)
}

fn vacuum_catalogs(dry: bool, fail: &mut bool) {
    if env_value("SPAWN_MAINTENANCE_CATALOGS").as_deref() == Some("0") {
        return;
    }
    let live = env_value("SPAWN_DATABASE_URL");
    let live_pd = live.as_deref().and_then(pg_port_db);
    for var in ["SPAWN_FLEET_TEST_DATABASE_URL", "SPAWN_TEST_DATABASE_URL"] {
        let Some(url) = env_value(var) else { continue };
        let diff = |((lp, ld), (tp, td)): ((&str, &str), (&str, &str))| lp != tp && ld != td;
        if !live_pd.zip(pg_port_db(&url)).is_some_and(diff) {
            *fail = true;
            continue;
        }
        if dry {
            continue;
        }
        let q = |sql: &str| {
            psql_command(&url, sql).and_then(|mut c| c.output().map_err(|e| e.to_string()))
        };
        let vac = format!("VACUUM (ANALYZE) {CATALOGS}");
        match q(OTHERS_SQL) {
            Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "0" => {
                *fail |= !q(&vac).is_ok_and(|r| r.status.success());
            }
            Ok(o) if o.status.success() => {}
            _ => *fail = true,
        }
    }
}

fn recent_inner(dir: &Path, cut: Duration) -> bool {
    let is_d =
        |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    ls(dir)
        .into_iter()
        .any(|p| !older(&p, cut) || (is_d(&p) && recent_inner(&p, cut)))
}

fn rm_dir(dir: &Path, fail: &mut bool) -> bool {
    chmod_u_rwx_no_symlinks(dir);
    let ok = fs::remove_dir_all(dir).is_ok();
    *fail |= !ok;
    ok
}

fn clean_tmp_and_cache(dry: bool, uid: u32, hm: &Path, fail: &mut bool) {
    let tmp = env_path("TMPDIR", PathBuf::from("/tmp"));
    let mins = env_u64("SPAWN_MAINTENANCE_SCRATCH_AGE_MIN", 1440);
    let s_age = Duration::from_secs(mins.max(env_u64("SPAWN_GATE_WALL_CLOCK_MINUTES", 0)) * 60);
    for dir in ls(&tmp) {
        let st = gate_owner_alive(&dir);
        let ok = nm(&dir)
            .strip_prefix("spawn-gate.")
            .is_some_and(|s| s.len() == 6);
        let dead = st != Some(true) && (st.is_some() || older(&dir, s_age));
        if ok
            && owned(&dir, uid, true)
            && dead
            && !dry
            && !dir_in_use_in_proc(&dir, Path::new("/proc"))
        {
            rm_dir(&dir, fail);
        }
    }
    let bdir = env_path(
        "SPAWN_BACKUP_DIR",
        hm.join(".local/share/spawn-rsi/backups"),
    );
    let keep = usize::try_from(env_u64("SPAWN_MAINTENANCE_KEEP_DUMPS", 5)).unwrap_or(5);
    *fail |= bdir.is_dir() && prune_dumps(&bdir, keep, dry).is_err();
    let cache = env_path("XDG_CACHE_HOME", hm.join(".cache"));
    let c_age = Duration::from_secs(env_u64("SPAWN_MAINTENANCE_CACHE_AGE_DAYS", 14) * 86_400);
    for entry in ls(&cache.join("spawn/gate-base")) {
        let s = nm(&entry);
        let suf = |(h, x): (&str, &str)| {
            hex64(h) && (x == "lock" || x.bytes().all(|b| b.is_ascii_digit()))
        };
        let ok = (hex64(s) || s.split_once('.').is_some_and(suf)) && owned(&entry, uid, false);
        if ok && older(&entry, c_age) && !dry {
            *fail |= fs::remove_file(&entry).is_err();
        }
    }
    for root in ls(&cache.join("spawn/gate-pg")) {
        let s = nm(&root);
        let tmp_ok = |x: &str| {
            x.split_once('.')
                .is_some_and(|(h, t)| hex64(h) && t.len() == 6)
        };
        let stale = owned(&root, uid, true)
            && match s.strip_prefix('.') {
                Some(x) => tmp_ok(x) && older(&root, Duration::from_hours(24)),
                None => {
                    hex64(s) && root.join("ready").is_file() && older(&root.join("ready"), c_age)
                }
            };
        if stale && !dry && rm_dir(&root, fail) {
            let _ = fs::remove_file(format!("{}.lock", root.display()));
        }
    }
}

pub(super) const DEFAULT_ARTIFACT_TTL_DAYS: u64 = 7;
pub(super) const DEFAULT_ARTIFACT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ArtifactRetention {
    pub ttl: Duration,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ArtifactCleanReport {
    pub scanned_blobs: usize,
    pub scanned_bytes: u64,
    pub expired_blobs: usize,
    pub capped_blobs: usize,
    pub freed_bytes: u64,
    pub remaining_bytes: u64,
}

struct ArtifactBlob {
    path: PathBuf,
    shard_canon: PathBuf,
    bytes: u64,
    mtime: SystemTime,
    active: bool,
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn real_subdir(parent_canon: &Path, dir: &Path) -> Result<Option<PathBuf>, String> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(None);
    }
    let canon =
        fs::canonicalize(dir).map_err(|e| format!("canonicalize {}: {e}", dir.display()))?;
    if !canon.starts_with(parent_canon) {
        return Ok(None);
    }
    Ok(Some(canon))
}

fn age_over(now: SystemTime, mtime: SystemTime, ttl: Duration) -> bool {
    now.duration_since(mtime).is_ok_and(|age| age > ttl)
}

fn select_artifact_prune(
    blobs: &[ArtifactBlob],
    policy: ArtifactRetention,
    now: SystemTime,
) -> (BTreeSet<usize>, BTreeSet<usize>) {
    let mut expired = BTreeSet::new();
    let mut capped = BTreeSet::new();
    let mut kept_bytes = 0_u64;
    for (i, b) in blobs.iter().enumerate() {
        if b.active {
            kept_bytes = kept_bytes.saturating_add(b.bytes);
        } else if age_over(now, b.mtime, policy.ttl) {
            expired.insert(i);
        } else {
            kept_bytes = kept_bytes.saturating_add(b.bytes);
        }
    }
    let mut recent: Vec<usize> = (0..blobs.len())
        .filter(|i| !blobs[*i].active && !expired.contains(i))
        .collect();
    recent
        .sort_by(|&a, &b| (blobs[a].mtime, &blobs[a].path).cmp(&(blobs[b].mtime, &blobs[b].path)));
    for idx in recent {
        if kept_bytes <= policy.max_bytes {
            break;
        }
        kept_bytes = kept_bytes.saturating_sub(blobs[idx].bytes);
        capped.insert(idx);
    }
    (expired, capped)
}

fn remove_artifact_blob(blob: &ArtifactBlob, root_canon: &Path) -> Result<Option<u64>, String> {
    let meta = match fs::symlink_metadata(&blob.path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stat {}: {e}", blob.path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.modified().ok() != Some(blob.mtime)
    {
        return Ok(None);
    }
    let parent = blob.path.parent().unwrap_or(root_canon);
    let canon_parent =
        fs::canonicalize(parent).map_err(|e| format!("canonicalize {}: {e}", parent.display()))?;
    if canon_parent != blob.shard_canon || !canon_parent.starts_with(root_canon) {
        return Ok(None);
    }
    match fs::remove_file(&blob.path) {
        Ok(()) => Ok(Some(blob.bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("remove {}: {e}", blob.path.display())),
    }
}

fn protected_with_manifest(root_canon: &Path, protected: &BTreeSet<String>) -> BTreeSet<String> {
    let mut all = protected.clone();
    let path = root_canon.join("registry-manifest.json");
    if let Ok(m) = fs::symlink_metadata(&path)
        && m.is_file()
        && !m.file_type().is_symlink()
        && m.len() <= 8 * 1024 * 1024
        && let Ok(text) = fs::read_to_string(&path)
    {
        collect_digests_from_text(&text, &mut all);
    }
    all
}

fn collect_artifact_blobs(
    root_canon: &Path,
    protected: &BTreeSet<String>,
) -> Result<Vec<ArtifactBlob>, String> {
    let mut blobs = Vec::new();
    for algo in ["sha256", "blake3"] {
        let Some(algo_canon) = real_subdir(root_canon, &root_canon.join(algo))? else {
            continue;
        };
        for shard in ls(&algo_canon) {
            if !lower_hex(nm(&shard), 2) {
                continue;
            }
            let Some(shard_canon) = real_subdir(&algo_canon, &shard)? else {
                continue;
            };
            for path in ls(&shard_canon) {
                let name = nm(&path);
                if !lower_hex(name, 64) {
                    continue;
                }
                let Ok(m) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if m.file_type().is_symlink() || !m.is_file() {
                    continue;
                }
                blobs.push(ArtifactBlob {
                    active: protected.contains(&format!("{algo}:{name}")),
                    path,
                    shard_canon: shard_canon.clone(),
                    bytes: m.len(),
                    mtime: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    Ok(blobs)
}

/// Bounded CAS cleanup of `node-artifacts/{sha256,blake3}/<2hex>/<64hex>`: evicts blobs older than
/// `policy.ttl` and then oldest-first to stay under `policy.max_bytes`, never touching digests in
/// `protected` (or `registry-manifest.json`). Never visits `raw-sessions/` or other subtrees, and
/// removes entries with pure-Rust `fs::remove_file` after symlink/parent/mtime re-verification.
pub(super) fn sweep_node_artifacts(
    root: &Path,
    policy: ArtifactRetention,
    protected: &BTreeSet<String>,
    now: SystemTime,
    dry: bool,
) -> Result<ArtifactCleanReport, String> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ArtifactCleanReport::default());
        }
        Err(e) => return Err(format!("stat {}: {e}", root.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "refusing non-directory or symlink root {}",
            root.display()
        ));
    }
    let root_canon =
        fs::canonicalize(root).map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
    if root_canon.parent().is_none() {
        return Err("refusing filesystem root".into());
    }
    let protected_all = protected_with_manifest(&root_canon, protected);
    let blobs = collect_artifact_blobs(&root_canon, &protected_all)?;

    let mut report = ArtifactCleanReport {
        scanned_blobs: blobs.len(),
        scanned_bytes: blobs
            .iter()
            .fold(0_u64, |acc, b| acc.saturating_add(b.bytes)),
        ..ArtifactCleanReport::default()
    };
    let (expired, capped) = select_artifact_prune(&blobs, policy, now);
    let mut selected: Vec<(usize, bool)> = expired
        .iter()
        .map(|&i| (i, false))
        .chain(capped.iter().map(|&i| (i, true)))
        .collect();
    selected.sort_unstable_by_key(|(i, _)| *i);
    let mut touched_shards = BTreeSet::new();
    for (idx, by_cap) in selected {
        let b = &blobs[idx];
        let removed = if dry {
            Some(b.bytes)
        } else {
            let removed = remove_artifact_blob(b, &root_canon)?;
            if removed.is_some() {
                touched_shards.insert(b.shard_canon.clone());
            }
            removed
        };
        if let Some(bytes) = removed {
            report.freed_bytes = report.freed_bytes.saturating_add(bytes);
            if by_cap {
                report.capped_blobs += 1;
            } else {
                report.expired_blobs += 1;
            }
        }
    }
    report.remaining_bytes = report.scanned_bytes.saturating_sub(report.freed_bytes);
    if !dry {
        for shard in touched_shards {
            let _ = fs::remove_dir(shard);
        }
    }
    Ok(report)
}

fn load_artifact_protection() -> Result<BTreeSet<String>, String> {
    let store = crate::config::open_store()?;
    let mut digests = store
        .nonterminal_task_artifact_refs()
        .map_err(|e| format!("nonterminal_task_artifact_refs: {e}"))?;
    let active = store
        .active_remote_job_refs()
        .map_err(|e| format!("active_remote_job_refs: {e}"))?;
    digests.extend(active.artifact_digests);
    let release = store
        .node_release()
        .map_err(|e| format!("node_release: {e}"))?;
    if let Some(rel) = release {
        digests.extend(rel.asset_digests().map(str::to_string));
    }
    Ok(digests)
}

/// Fail-closed wrapper: skips cleanup (returns `Ok(None)`) when active-task/job protection refs
/// cannot be loaded from PostgreSQL rather than risking deleting referenced blobs.
pub(super) fn sweep_node_artifacts_guarded(
    root: &Path,
    policy: ArtifactRetention,
    protected: Result<BTreeSet<String>, String>,
    now: SystemTime,
    dry: bool,
) -> Result<Option<ArtifactCleanReport>, String> {
    let Ok(refs) = protected else {
        return Ok(None);
    };
    sweep_node_artifacts(root, policy, &refs, now, dry).map(Some)
}

pub(super) fn artifact_retention_from_env() -> ArtifactRetention {
    let days = env_u64(
        "SPAWN_MAINTENANCE_ARTIFACT_TTL_DAYS",
        DEFAULT_ARTIFACT_TTL_DAYS,
    );
    ArtifactRetention {
        ttl: Duration::from_secs(days.saturating_mul(86_400)),
        max_bytes: env_u64(
            "SPAWN_MAINTENANCE_ARTIFACT_MAX_BYTES",
            DEFAULT_ARTIFACT_MAX_BYTES,
        ),
    }
}

pub(super) fn node_artifacts_dir(hm: &Path) -> PathBuf {
    env_value("SPAWN_NODE_ARTIFACTS").map_or_else(
        || env_path("SPAWN_RSI_DIR", hm.join(".local/share/spawn-rsi")).join("node-artifacts"),
        PathBuf::from,
    )
}

fn clean_node_artifacts(dry: bool, uid: u32, hm: &Path, fail: &mut bool) {
    let root = node_artifacts_dir(hm);
    if !owned(&root, uid, true) {
        return;
    }
    let policy = artifact_retention_from_env();
    match sweep_node_artifacts_guarded(
        &root,
        policy,
        load_artifact_protection(),
        SystemTime::now(),
        dry,
    ) {
        Ok(Some(rep)) if rep.freed_bytes > 0 || dry => {
            eprintln!(
                "ops maintenance: node-artifacts {}: scanned {} blobs ({} bytes), freed {} bytes ({} expired, {} over-cap blobs)",
                if dry { "dry-run" } else { "cleanup" },
                rep.scanned_blobs,
                rep.scanned_bytes,
                rep.freed_bytes,
                rep.expired_blobs,
                rep.capped_blobs
            );
        }
        Ok(Some(_)) => {}
        Ok(None) => {
            eprintln!(
                "ops maintenance: skipping node-artifacts cleanup (active-task protection unavailable)"
            );
        }
        Err(e) => {
            eprintln!("ops maintenance: node-artifacts cleanup failed: {e}");
            *fail = true;
        }
    }
}

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a != "--dry-run") {
        return 2;
    }
    let dry = !args.is_empty() || env_value("SPAWN_MAINTENANCE_DRY_RUN").as_deref() == Some("1");
    let (uid, hm, mut fail) = (rustix::process::geteuid().as_raw(), home(), false);
    clean_tmp_and_cache(dry, uid, &hm, &mut fail);
    clean_node_artifacts(dry, uid, &hm, &mut fail);
    vacuum_catalogs(dry, &mut fail);
    let ws = env_value("SPAWN_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .filter(|w| owned(w, uid, true));
    let Some(ws) = ws else { return i32::from(fail) };
    let cut = Duration::from_secs(env_u64("SPAWN_MAINTENANCE_WORKSPACE_AGE_DAYS", 7) * 86_400);
    let par = ws.parent().unwrap_or(&ws).to_path_buf();
    for (root, pre, inner) in [
        (par.clone(), "ws-archive-", false),
        (par.join("archive"), "ws-", false),
        (ws.join("archive"), "ws-", false),
        (ws, "agent_worker_", true),
    ] {
        for dir in ls(&root) {
            let ok = nm(&dir).starts_with(pre) && owned(&dir, uid, true) && older(&dir, cut);
            if ok
                && !(inner && recent_inner(&dir, cut))
                && !dir_in_use_in_proc(&dir, Path::new("/proc"))
            {
                fail |= safe_remove_workspace_dir(&root, &dir, dry).is_err();
            }
        }
    }
    i32::from(fail)
}

#[cfg(test)]
mod tests {
    use super::{ArtifactRetention, sweep_node_artifacts, sweep_node_artifacts_guarded};
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    fn hex_blob(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    fn write_aged_file(path: &Path, bytes: usize, mtime: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![7_u8; bytes]).unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(mtime))
            .unwrap();
    }

    fn write_blob(root: &Path, algo: &str, name: &str, bytes: usize, mtime: SystemTime) -> PathBuf {
        let shard = &name[..2];
        let path = root.join(algo).join(shard).join(name);
        write_aged_file(&path, bytes, mtime);
        path
    }

    fn digest(algo: &str, name: &str) -> String {
        format!("{algo}:{name}")
    }

    #[test]
    fn node_artifacts_ttl_keeps_recent_manifest_and_active_and_prunes_older() {
        let sc = crate::test_scratch::TestScratch::new("ops", "art-ttl");
        let root = sc.path().join("node-artifacts");
        let now = SystemTime::now();
        let day = Duration::from_hours(24);
        let policy = ArtifactRetention {
            ttl: 7 * day,
            max_bytes: u64::MAX,
        };
        let old_name = hex_blob(0x11);
        let fresh_name = hex_blob(0x22);
        let exact_name = hex_blob(0x23);
        let prot_name = hex_blob(0x33);
        let man_name = hex_blob(0x44);

        let old_blob = write_blob(&root, "sha256", &old_name, 1024, now - 10 * day);
        let old_shard = old_blob.parent().unwrap().to_path_buf();
        let fresh_blob = write_blob(&root, "sha256", &fresh_name, 100, now - 2 * day);
        let exact_blob = write_blob(&root, "sha256", &exact_name, 100, now - 6 * day);
        let prot_blob = write_blob(&root, "blake3", &prot_name, 200, now - 40 * day);
        let man_blob = write_blob(&root, "sha256", &man_name, 300, now - 60 * day);

        fs::create_dir_all(&root).unwrap();
        let manifest_json = format!(
            "{{\"pack\":{{\"digest\":\"{}\"}}}}",
            digest("sha256", &man_name)
        );
        fs::write(root.join("registry-manifest.json"), &manifest_json).unwrap();

        let raw_seg = root.join("raw-sessions/v1/node/k/aa/deadbeef.srw1");
        write_aged_file(&raw_seg, 5000, now - 90 * day);

        let protected: BTreeSet<String> = [digest("blake3", &prot_name)].into_iter().collect();

        let dry = sweep_node_artifacts(&root, policy, &protected, now, true).unwrap();
        assert_eq!((dry.expired_blobs, dry.capped_blobs), (1, 0));
        assert_eq!((dry.freed_bytes, dry.remaining_bytes), (1024, 700));
        assert!(old_blob.exists(), "dry-run must not unlink files");

        let rep = sweep_node_artifacts(&root, policy, &protected, now, false).unwrap();
        assert_eq!((rep.expired_blobs, rep.capped_blobs), (1, 0));
        assert_eq!((rep.freed_bytes, rep.remaining_bytes), (1024, 700));
        assert!(!old_blob.exists() && !old_shard.exists());
        assert!(fresh_blob.exists() && exact_blob.exists());
        assert!(prot_blob.exists() && man_blob.exists());
        assert!(
            raw_seg.exists(),
            "raw-sessions archive must never be visited"
        );
    }

    #[test]
    fn node_artifacts_cap_evicts_oldest_non_active_and_never_active_blobs() {
        let sc = crate::test_scratch::TestScratch::new("ops", "art-cap");
        let root = sc.path().join("node-artifacts");
        let now = SystemTime::now();
        let day = Duration::from_hours(24);
        let policy = ArtifactRetention {
            ttl: 30 * day,
            max_bytes: 300,
        };
        let names: Vec<String> = (1_u8..=5).map(hex_blob).collect();
        let mut blobs = Vec::new();
        for (idx, name) in names.iter().enumerate() {
            let mtime = now - day * u32::try_from(5 - idx).unwrap_or(5);
            blobs.push(write_blob(&root, "sha256", name, 100, mtime));
        }
        let protected: BTreeSet<String> = [digest("sha256", &names[0])].into_iter().collect();

        let rep = sweep_node_artifacts(&root, policy, &protected, now, false).unwrap();
        assert_eq!((rep.expired_blobs, rep.capped_blobs), (0, 2));
        assert_eq!((rep.freed_bytes, rep.remaining_bytes), (200, 300));
        assert!(blobs[0].exists(), "protected oldest blob must survive cap");
        assert!(
            !blobs[1].exists() && !blobs[2].exists(),
            "oldest non-active evicted first"
        );
        assert!(blobs[3].exists() && blobs[4].exists());

        let tiny_cap = ArtifactRetention {
            ttl: 30 * day,
            max_bytes: 50,
        };
        let rep2 = sweep_node_artifacts(&root, tiny_cap, &protected, now, false).unwrap();
        assert_eq!(rep2.capped_blobs, 2);
        assert_eq!(rep2.remaining_bytes, 100, "protected bytes may exceed cap");
        assert!(blobs[0].exists() && !blobs[3].exists() && !blobs[4].exists());
    }

    #[test]
    fn node_artifacts_fail_closed_and_refuses_symlink_escape() {
        let sc = crate::test_scratch::TestScratch::new("ops", "art-safe");
        let root = sc.path().join("node-artifacts");
        let now = SystemTime::now();
        let policy = ArtifactRetention {
            ttl: Duration::from_mins(1),
            max_bytes: 1,
        };
        let victim_name = hex_blob(0x55);
        let old_blob = write_blob(
            &root,
            "sha256",
            &victim_name,
            500,
            now - Duration::from_hours(2),
        );

        let skipped = sweep_node_artifacts_guarded(
            &root,
            policy,
            Err("database unavailable".into()),
            now,
            false,
        )
        .unwrap();
        assert!(skipped.is_none());
        assert!(
            old_blob.exists(),
            "fail-closed skip must not delete anything"
        );

        let outside = sc.path().join("outside");
        write_aged_file(
            &outside.join("aa").join(&victim_name),
            500,
            now - Duration::from_hours(2),
        );
        let outside_blob = outside.join("aa").join(&victim_name);
        let linked_root = sc.path().join("linked-artifacts");
        fs::create_dir_all(&linked_root).unwrap();
        symlink(&outside, linked_root.join("sha256")).unwrap();

        sweep_node_artifacts(&linked_root, policy, &BTreeSet::new(), now, false).unwrap();
        assert!(
            outside_blob.exists(),
            "symlinked algo dir must not be followed"
        );

        let link_name = hex_blob(0x66);
        let link_path = root.join("sha256").join(&link_name[..2]).join(&link_name);
        fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        symlink(&outside_blob, &link_path).unwrap();
        sweep_node_artifacts(&root, policy, &BTreeSet::new(), now, false).unwrap();
        assert!(outside_blob.exists());
        assert!(
            link_path.symlink_metadata().is_ok(),
            "blob symlinks are left alone"
        );

        let link_root = sc.path().join("symlink-root");
        symlink(&root, &link_root).unwrap();
        assert!(sweep_node_artifacts(&link_root, policy, &BTreeSet::new(), now, false).is_err());
    }
}

//! `spawn ops maintenance [--dry-run]`: hourly cleanup & test catalog vacuum.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, process::Command};

use crate::config::env_value;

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

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a != "--dry-run") {
        return 2;
    }
    let dry = !args.is_empty() || env_value("SPAWN_MAINTENANCE_DRY_RUN").as_deref() == Some("1");
    let (uid, hm, mut fail) = (rustix::process::geteuid().as_raw(), home(), false);
    clean_tmp_and_cache(dry, uid, &hm, &mut fail);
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

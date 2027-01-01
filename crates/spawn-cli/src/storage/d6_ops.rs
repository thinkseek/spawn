//! `spawn storage`: pure-D6 operational CLI (`reconcile`, `gc`, `verify-bundle`) and `.gc-fence` binding.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use spawn_cas::{CAS_MARKER, CasError, DEFAULT_PERSISTENT_GC_GRACE, GcFenceBinding};
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, GcFenceStatus, GitBorderAdapter, LocalOnlyLargeFile,
    RefLedger, bind_store_gc_fence, check_gc_fence_with, reconcile_refs_journal,
    run_persistent_gc_for_ledger, verify_bundle_snapshot_roundtrip,
};
use spawn_postgres::PostgresStore;

use crate::config::{D6RuntimeConfig, Flags, env_value, open_store};
use crate::sources::PostgresRefLedger;

pub(crate) const USAGE: &str = "\
usage: spawn storage reconcile [--root <dir>] [--cas-dir <dir>] [--reason <prefix>] [--json]
       spawn storage gc [--root <dir>] [--cas-dir <dir>] [--grace-secs <secs>] [--json]
       spawn storage verify-bundle --bundle <output-path> [--project <name>] [--repo <bare repo>] [--root <dir>] [--cas-dir <dir>] [--json]";

#[derive(Debug, Clone, PartialEq, Eq)]
enum StorageCommand {
    Reconcile {
        cas_dir: PathBuf,
        reason_prefix: String,
        json: bool,
    },
    Gc {
        cas_dir: PathBuf,
        grace: Duration,
        json: bool,
    },
    VerifyBundle {
        cas_dir: PathBuf,
        bundle_path: PathBuf,
        project: Option<String>,
        repo: Option<PathBuf>,
        json: bool,
    },
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match parse_storage_command(rest)? {
        StorageCommand::Reconcile {
            cas_dir,
            reason_prefix,
            json,
        } => run_reconcile(&cas_dir, &reason_prefix, json),
        StorageCommand::Gc {
            cas_dir,
            grace,
            json,
        } => run_gc(&cas_dir, grace, json),
        StorageCommand::VerifyBundle {
            cas_dir,
            bundle_path,
            project,
            repo,
            json,
        } => run_verify_bundle(
            &cas_dir,
            &bundle_path,
            project.as_deref(),
            repo.as_deref(),
            json,
        ),
    }
}

pub(crate) fn ensure_store_gc_fence_bound(
    store: &CasMerkleStore,
    pg: &PostgresStore,
) -> Result<GcFenceStatus, String> {
    let live_binding = live_gc_identity(pg)?;
    bind_store_gc_fence(store, &live_binding).map_err(|e| format!("bind .gc-fence: {e}"))?;
    match check_gc_fence_with(store, &live_binding, || pg.latest_ref_log_seq()) {
        Ok(status) => Ok(status),
        Err(D6StoreError::Cas(CasError::GcFenceBehindJournal {
            pg_latest_ref_seq,
            journal_latest_seq,
        })) => {
            let ledger = crate::sources::BorrowedPgRefLedger::new(pg);
            reconcile_refs_journal(store, &ledger, pg_latest_ref_seq, "auto:reconcile").map_err(
                |e| {
                    format!(
                        "GC fence check failed (PG ref log {pg_latest_ref_seq} trails \
                         refs.journal {journal_latest_seq}) and auto-reconcile failed: {e}"
                    )
                },
            )?;
            check_gc_fence_with(store, &live_binding, || pg.latest_ref_log_seq())
                .map_err(|e| format!("GC fence check failed: {e}"))
        }
        Err(e) => Err(format!("GC fence check failed: {e}")),
    }
}

fn parse_allowed_flags(args: &[String], allowed: &[&str]) -> Result<Flags, String> {
    let flags = Flags::parse_with_switches(args, &["json"]).map_err(|e| format!("{e}\n{USAGE}"))?;
    if let Some(bad) = flags.names().find(|n| !allowed.contains(n)) {
        return Err(format!("unknown flag --{bad}\n{USAGE}"));
    }
    Ok(flags)
}

fn non_empty_flag(flags: &Flags, name: &str) -> Result<Option<String>, String> {
    match flags.get(name) {
        Some(v) if v.trim().is_empty() => Err(format!("--{name} must not be empty")),
        other => Ok(other),
    }
}

fn parse_storage_command(rest: &[String]) -> Result<StorageCommand, String> {
    let Some((sub, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match sub.as_str() {
        "reconcile" => {
            let flags = parse_allowed_flags(tail, &["root", "cas-dir", "reason", "json"])?;
            Ok(StorageCommand::Reconcile {
                cas_dir: resolve_cas_dir_from_flags(&flags)?,
                reason_prefix: non_empty_flag(&flags, "reason")?
                    .unwrap_or_else(|| "cli:reconcile".into()),
                json: flags.switch("json"),
            })
        }
        "gc" => {
            let flags = parse_allowed_flags(tail, &["root", "cas-dir", "grace-secs", "json"])?;
            let grace = match non_empty_flag(&flags, "grace-secs")? {
                Some(raw) => match raw.trim().parse::<u64>() {
                    Ok(0) => {
                        return Err(
                            "--grace-secs must be at least 1 (0 risks deleting objects before ref update)"
                                .into(),
                        );
                    }
                    Ok(secs) => Duration::from_secs(secs),
                    Err(_) => {
                        return Err(format!(
                            "--grace-secs must be a non-negative integer, got {raw:?}"
                        ));
                    }
                },
                None => DEFAULT_PERSISTENT_GC_GRACE,
            };
            Ok(StorageCommand::Gc {
                cas_dir: resolve_cas_dir_from_flags(&flags)?,
                grace,
                json: flags.switch("json"),
            })
        }
        "verify-bundle" => {
            let flags = parse_allowed_flags(
                tail,
                &["bundle", "project", "repo", "root", "cas-dir", "json"],
            )?;
            let cas_dir = resolve_cas_dir_from_flags(&flags)?;
            let bundle_raw = non_empty_flag(&flags, "bundle")?
                .ok_or_else(|| format!("--bundle <output-path> is required\n{USAGE}"))?;
            let project = non_empty_flag(&flags, "project")?;
            let raw_repo = match non_empty_flag(&flags, "repo")? {
                Some(v) => Some(v),
                None if project.is_none() => match env_value("SPAWN_REPO") {
                    Some(v) if v.trim().is_empty() => return Err("--repo must not be empty".into()),
                    other => other,
                },
                None => None,
            };
            let repo = raw_repo
                .map(|v| normalize_non_symlink_path(Path::new(&v), "bare repo path", false))
                .transpose()?;
            let forbidden: Vec<&Path> = repo.as_deref().into_iter().collect();
            let bundle_path =
                validate_bundle_output_path(Path::new(&bundle_raw), &cas_dir, &forbidden)?;
            Ok(StorageCommand::VerifyBundle {
                cas_dir,
                bundle_path,
                project,
                repo,
                json: flags.switch("json"),
            })
        }
        _ => Err(format!("unknown storage subcommand {sub}\n{USAGE}")),
    }
}

fn ensure_existing_dir_not_symlink(path: &Path, label: &str) -> Result<(), String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("{label} {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{label} must not be a symlink: {}", path.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{label} is not a directory: {}", path.display()));
    }
    Ok(())
}

fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|e| format!("read current directory: {e}"))?
            .join(path))
    }
}

fn normalize_non_symlink_path(
    path: &Path,
    label: &str,
    require_dir: bool,
) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("{label} must not be a symlink: {}", path.display()))
        }
        Ok(meta) if require_dir && !meta.is_dir() => {
            Err(format!("{label} is not a directory: {}", path.display()))
        }
        Ok(_) => {
            fs::canonicalize(path).map_err(|e| format!("resolve {label} {}: {e}", path.display()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => absolutize(path),
        Err(err) => Err(format!("stat {label} {}: {err}", path.display())),
    }
}

fn resolve_cas_dir_from_flags(flags: &Flags) -> Result<PathBuf, String> {
    let validated_root = non_empty_flag(flags, "root")?
        .map(|raw| {
            let p = PathBuf::from(raw);
            ensure_existing_dir_not_symlink(&p, "workspace root")?;
            Ok::<_, String>(spawn_host::canonical_root(&p))
        })
        .transpose()?;
    if let Some(explicit) = non_empty_flag(flags, "cas-dir")? {
        return normalize_non_symlink_path(Path::new(&explicit), "cas dir", true);
    }
    let cfg = D6RuntimeConfig::from_env()?;
    if let Some(env_cas) = cfg.cas_dir {
        return normalize_non_symlink_path(&env_cas, "cas dir", true);
    }
    let root = if let Some(root) = validated_root {
        root
    } else if let Some(env_root) = env_value("SPAWN_WORKSPACE_ROOT") {
        let p = PathBuf::from(&env_root);
        ensure_existing_dir_not_symlink(&p, "workspace root")?;
        spawn_host::canonical_root(&p)
    } else {
        return Err(
            "missing CAS location: pass --cas-dir <dir>, --root <dir>, or set SPAWN_D6_CAS_DIR / SPAWN_WORKSPACE_ROOT"
                .into(),
        );
    };
    Ok(cfg.effective_cas_dir(&root))
}

fn is_macos_root_system_symlink(cur: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if let Some(target) = match cur.to_str() {
        Some("/var") => Some("private/var"),
        Some("/tmp") => Some("private/tmp"),
        Some("/etc") => Some("private/etc"),
        _ => None,
    } {
        return fs::read_link(cur)
            .ok()
            .is_some_and(|l| l == Path::new(target));
    }
    let _ = cur;
    false
}

fn resolve_path_via_existing_ancestor(path: &Path) -> Result<PathBuf, String> {
    let mut normalized = PathBuf::new();
    for comp in absolutize(path)?.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    let (mut suffix, mut cursor) = (Vec::new(), normalized.as_path());
    loop {
        match fs::symlink_metadata(cursor) {
            Ok(_) => {
                let mut resolved = fs::canonicalize(cursor)
                    .map_err(|e| format!("canonicalize {}: {e}", cursor.display()))?;
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let (Some(name), Some(parent)) = (cursor.file_name(), cursor.parent()) else {
                    return Ok(normalized);
                };
                suffix.push(name.to_os_string());
                cursor = parent;
            }
            Err(err) => return Err(format!("stat {}: {err}", cursor.display())),
        }
    }
}

fn walk_bundle_components_no_symlink_with(
    abs: &Path,
    is_allowed_system_symlink: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let components: Vec<Component<'_>> = abs.components().collect();
    let (mut cur, mut missing_seen) = (PathBuf::new(), false);
    for (idx, comp) in components.iter().enumerate() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir if missing_seen => {
                return Err(format!(
                    "bundle output path must not traverse '..' through non-existent directory: {}",
                    abs.display()
                ));
            }
            Component::ParentDir => {
                if !cur.pop() {
                    return Err(format!(
                        "invalid bundle output parent path: {}",
                        abs.display()
                    ));
                }
            }
            Component::Normal(part) => {
                cur.push(part);
                if missing_seen {
                    continue;
                }
                let has_more = idx + 1 < components.len();
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        let is_dir = if meta.file_type().is_symlink() {
                            if !is_allowed_system_symlink(&cur) {
                                return Err(format!(
                                    "bundle output path must not traverse or point to a symlink: {}",
                                    cur.display()
                                ));
                            }
                            !has_more
                                || fs::metadata(&cur)
                                    .map_err(|e| {
                                        format!("stat bundle path {}: {e}", cur.display())
                                    })?
                                    .is_dir()
                        } else {
                            meta.is_dir()
                        };
                        if has_more && !is_dir {
                            return Err(format!(
                                "bundle parent is not a directory: {}",
                                cur.display()
                            ));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => missing_seen = true,
                    Err(err) => return Err(format!("stat bundle path {}: {err}", cur.display())),
                }
            }
        }
    }
    Ok(cur)
}

fn reject_bundle_target_if_exists(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(format!(
            "bundle path must not be a symlink: {}",
            path.display()
        )),
        Ok(m) if m.is_dir() => Err(format!("bundle path is a directory: {}", path.display())),
        Ok(_) => Err(format!(
            "bundle output path already exists (refusing to overwrite): {}",
            path.display()
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("stat bundle path {}: {err}", path.display())),
    }
}

fn reject_under(resolved: &Path, root: &Path, label: &str) -> Result<(), String> {
    let resolved_root = resolve_path_via_existing_ancestor(root)?;
    if resolved == resolved_root || resolved.starts_with(&resolved_root) {
        return Err(format!(
            "refusing to write bundle inside {label} {}: {}",
            resolved_root.display(),
            resolved.display()
        ));
    }
    Ok(())
}

fn validate_bundle_output_path(
    raw: &Path,
    cas_dir: &Path,
    forbidden_repos: &[&Path],
) -> Result<PathBuf, String> {
    let bytes = raw.as_os_str().as_encoded_bytes();
    if raw.as_os_str().is_empty()
        || bytes.contains(&0)
        || bytes.ends_with(b"/")
        || bytes.ends_with(b"\\")
        || !matches!(raw.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(format!(
            "bundle output path must name a file: {}",
            raw.display()
        ));
    }
    let walked =
        walk_bundle_components_no_symlink_with(&absolutize(raw)?, is_macos_root_system_symlink)?;
    let resolved = resolve_path_via_existing_ancestor(&walked)?;
    reject_bundle_target_if_exists(&resolved)?;
    reject_under(&resolved, cas_dir, "CAS directory")?;
    for repo in forbidden_repos {
        reject_under(&resolved, repo, "bare repo")?;
    }
    Ok(resolved)
}

fn cas_is_initialized(cas_dir: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(cas_dir) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!(
                "cas dir must not be a symlink: {}",
                cas_dir.display()
            ));
        }
        Ok(m) if !m.is_dir() => {
            return Err(format!("cas dir is not a directory: {}", cas_dir.display()));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("stat cas dir {}: {e}", cas_dir.display())),
    }
    let marker = cas_dir.join(CAS_MARKER);
    match fs::symlink_metadata(&marker) {
        Ok(m) if m.file_type().is_symlink() => Err(format!(
            "CAS marker must not be a symlink: {}",
            marker.display()
        )),
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat CAS marker {}: {e}", marker.display())),
    }
}

fn live_gc_identity(pg: &PostgresStore) -> Result<GcFenceBinding, String> {
    let id = pg
        .database_identity()
        .map_err(|e| format!("query PostgreSQL database identity: {e}"))?;
    Ok(GcFenceBinding {
        db_system_id: id.db_system_id,
        db_oid: id.db_oid,
        schema_name: id.schema_name,
    })
}

fn live_gc_binding(pg: &PostgresStore) -> Result<(GcFenceBinding, u64), String> {
    let binding = live_gc_identity(pg)?;
    let seq = pg
        .latest_ref_log_seq()
        .map_err(|e| format!("query latest spawn_ref_log seq: {e}"))?;
    Ok((binding, seq))
}

fn open_bound_cas(
    cas_dir: &Path,
    pg: &PostgresStore,
    action: &str,
    check_seq: bool,
) -> Result<(CasMerkleStore, GcFenceBinding, u64), String> {
    if !cas_is_initialized(cas_dir)? {
        return Err(format!(
            "CAS store is not initialized in {}; refusing {action}",
            cas_dir.display()
        ));
    }
    let live = live_gc_identity(pg)?;
    let store = CasMerkleStore::open(cas_dir)
        .map_err(|e| format!("open CAS store {}: {e}", cas_dir.display()))?;
    let Some(bound) = store
        .cas()
        .read_gc_fence()
        .map_err(|e| format!("read .gc-fence: {e}"))?
    else {
        return Err(format!(
            "CAS store {} has no .gc-fence binding; refusing {action}",
            cas_dir.display()
        ));
    };
    if bound != live {
        return Err(format!(
            "GC fence check failed before {action}: CAS .gc-fence ({}:{}:{}) does not match live PostgreSQL ({}:{}:{})",
            bound.db_system_id,
            bound.db_oid,
            bound.schema_name,
            live.db_system_id,
            live.db_oid,
            live.schema_name
        ));
    }
    let pg_seq = if check_seq {
        check_gc_fence_with(&store, &live, || pg.latest_ref_log_seq())
            .map_err(|e| format!("GC fence check failed before {action}: {e}"))?
            .pg_latest_ref_seq
    } else {
        pg.latest_ref_log_seq()
            .map_err(|e| format!("query latest spawn_ref_log seq: {e}"))?
    };
    Ok((store, live, pg_seq))
}

fn emit_report(as_json: bool, report: &Value, human: &str) -> Result<(), String> {
    if as_json {
        let text = serde_json::to_string_pretty(report)
            .map_err(|e| format!("serialize JSON report: {e}"))?;
        println!("{text}");
    } else {
        println!("{human}");
    }
    Ok(())
}

fn run_reconcile(cas_dir: &Path, reason_prefix: &str, as_json: bool) -> Result<i32, String> {
    let pg = Arc::new(open_store()?);
    let (store, _, pg_before) = open_bound_cas(cas_dir, &pg, "reconcile", false)?;
    let ledger = PostgresRefLedger::new(Arc::clone(&pg));
    let r = reconcile_refs_journal(&store, &ledger, pg_before, reason_prefix)
        .map_err(|e| format!("reconcile refs.journal failed: {e}"))?;
    let (_, pg_after) = live_gc_binding(&pg)?;
    let aligned = pg_after >= r.last_journal_seq;
    let cas_s = cas_dir.to_string_lossy();
    let payload = json!({
        "schema_version": 1, "action": "reconcile", "cas_dir": cas_s,
        "reason_prefix": reason_prefix, "entries_considered": r.entries_considered,
        "entries_replayed": r.entries_replayed, "already_applied": r.already_applied,
        "last_journal_seq": r.last_journal_seq, "pg_latest_ref_seq_before": pg_before,
        "pg_latest_ref_seq_after": pg_after, "last_ledger_seq": r.last_ledger_seq,
        "gc_fence_aligned": aligned,
    });
    let human = format!(
        "spawn storage reconcile: cas_dir={cas_s} replayed={}/{} already_applied={} pg_seq={pg_before}->{pg_after} journal_seq={} aligned={aligned}",
        r.entries_replayed, r.entries_considered, r.already_applied, r.last_journal_seq
    );
    emit_report(as_json, &payload, &human)?;
    if !aligned {
        eprintln!(
            "spawn storage reconcile: reconcile incomplete: PostgreSQL ref log seq {pg_after} still trails refs.journal seq {} (gc_fence_aligned=false); GC will refuse until PG catches up",
            r.last_journal_seq
        );
        return Ok(1);
    }
    Ok(0)
}

fn run_gc(cas_dir: &Path, grace: Duration, as_json: bool) -> Result<i32, String> {
    if grace < Duration::from_secs(1) {
        return Err("--grace-secs must be at least 1".into());
    }
    let pg = Arc::new(open_store()?);
    let (store, live, pg_seq) = open_bound_cas(cas_dir, &pg, "gc", true)?;
    let ledger = PostgresRefLedger::new(Arc::clone(&pg));
    let r = run_persistent_gc_for_ledger(&store, &ledger, &live, pg_seq, grace)
        .map_err(|e| format!("persistent GC failed: {e}"))?;
    let del_objs: Vec<String> = r.deleted_objects.iter().map(ToString::to_string).collect();
    let del_idx: Vec<String> = r
        .deleted_chunk_indices
        .iter()
        .map(ToString::to_string)
        .collect();
    let cas_s = cas_dir.to_string_lossy();
    let grace_secs = grace.as_secs();
    let payload = json!({
        "schema_version": 1, "action": "gc", "cas_dir": cas_s, "grace_secs": grace_secs,
        "pg_latest_ref_seq": pg_seq, "roots": r.roots, "reachable_objects": r.reachable_objects,
        "deleted_objects": del_objs, "deleted_object_count": del_objs.len(),
        "deleted_chunk_indices": del_idx, "deleted_chunk_index_count": del_idx.len(),
        "deferred_objects": r.deferred_objects, "deferred_chunk_indices": r.deferred_chunk_indices,
        "freed_bytes": r.freed_bytes,
    });
    let human = format!(
        "spawn storage gc: cas_dir={cas_s} roots={} reachable={} deleted_objects={} deleted_chunk_indices={} deferred_objects={} deferred_chunk_indices={} freed_bytes={} grace_secs={grace_secs}",
        r.roots,
        r.reachable_objects,
        del_objs.len(),
        del_idx.len(),
        r.deferred_objects,
        r.deferred_chunk_indices,
        r.freed_bytes
    );
    emit_report(as_json, &payload, &human)?;
    Ok(0)
}

struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_bundle_stage_dir(parent: &Path) -> Result<(DirGuard, PathBuf), String> {
    let (rng, pid) = (SystemRandom::new(), std::process::id());
    for _ in 0..16 {
        let mut nonce = [0_u8; 16];
        rng.fill(&mut nonce)
            .map_err(|_| "generate random nonce for verify-bundle staging directory".to_string())?;
        let hex = nonce.iter().fold(String::with_capacity(32), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        });
        let stage_dir = parent.join(format!(".verify-bundle-{pid}-{hex}.d"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&stage_dir) {
            Ok(()) => return Ok((DirGuard(stage_dir.clone()), stage_dir.join("bundle.tmp"))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!(
                    "create exclusive bundle staging directory {}: {e}",
                    stage_dir.display()
                ));
            }
        }
    }
    Err(format!(
        "exhausted retries creating exclusive bundle staging directory in {}",
        parent.display()
    ))
}

fn resolve_bundle_project_and_repos(
    project: Option<&str>,
    repo: Option<&Path>,
    ledger: &PostgresRefLedger,
) -> Result<(String, Vec<PathBuf>), String> {
    let mut forbidden: Vec<PathBuf> = repo.into_iter().map(Path::to_path_buf).collect();
    if let Some(proj) = project {
        let p = Path::new(proj);
        if p.join("HEAD").is_file()
            && p.join("objects").is_dir()
            && !forbidden.iter().any(|f| f == p)
        {
            forbidden.push(p.to_path_buf());
        }
        return Ok((proj.to_string(), forbidden));
    }
    if let Some(r) = repo {
        return Ok((r.to_string_lossy().into_owned(), forbidden));
    }
    let projects: BTreeSet<String> = ledger
        .list_refs(None)
        .map_err(|e| format!("list ledger refs for verify-bundle: {e}"))?
        .into_iter()
        .filter(|r| r.kind != D6RefKind::Wip)
        .map(|r| r.project)
        .collect();
    if projects.len() == 1
        && let Some(only) = projects.iter().next().cloned()
    {
        return Ok((only, forbidden));
    }
    Err(format!(
        "missing --project <name> (or --repo <bare repo>; found {} non-WIP project(s) in RefLedger)",
        projects.len()
    ))
}

fn publish_bundle_create_new(staged: &Path, dest: &Path) -> Result<(), String> {
    match fs::hard_link(staged, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(format!(
            "bundle output path already exists (refusing to overwrite): {}",
            dest.display()
        )),
        Err(link_err) => {
            reject_bundle_target_if_exists(dest)?;
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest)
                .map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        format!(
                            "bundle output path already exists (refusing to overwrite): {}",
                            dest.display()
                        )
                    } else {
                        format!(
                            "publish bundle {} (hard_link failed: {link_err}): {e}",
                            dest.display()
                        )
                    }
                })?;
            let res = File::open(staged)
                .and_then(|mut src| io::copy(&mut src, &mut out))
                .and_then(|_| out.sync_all());
            drop(out);
            if let Err(err) = res {
                let _ = fs::remove_file(dest);
                return Err(format!("copy verified bundle to {}: {err}", dest.display()));
            }
            Ok(())
        }
    }
}

fn large_file_json(item: &LocalOnlyLargeFile) -> Value {
    json!({
        "snapshot": item.snapshot.to_string(),
        "path": item.path.shown(),
        "digest": item.digest.to_string(),
        "size": item.size,
    })
}

fn run_verify_bundle(
    cas_dir: &Path,
    bundle_path: &Path,
    project: Option<&str>,
    repo: Option<&Path>,
    as_json: bool,
) -> Result<i32, String> {
    let pg = Arc::new(open_store()?);
    let (store, _, _) = open_bound_cas(cas_dir, &pg, "verify-bundle", true)?;
    let ledger = PostgresRefLedger::new(Arc::clone(&pg));
    let (project, forbidden_repos) = resolve_bundle_project_and_repos(project, repo, &ledger)?;
    let forbidden: Vec<&Path> = forbidden_repos.iter().map(PathBuf::as_path).collect();
    let validated = validate_bundle_output_path(bundle_path, cas_dir, &forbidden)?;
    let parent = validated.parent().ok_or_else(|| {
        format!(
            "bundle output path has no parent directory: {}",
            validated.display()
        )
    })?;
    let file_name = validated.file_name().ok_or_else(|| {
        format!(
            "bundle output path has no file name: {}",
            validated.display()
        )
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("create bundle directory {}: {e}", parent.display()))?;
    ensure_existing_dir_not_symlink(parent, "bundle parent")?;
    let canon_parent = fs::canonicalize(parent)
        .map_err(|e| format!("canonicalize bundle parent {}: {e}", parent.display()))?;
    let final_bundle = canon_parent.join(file_name);
    let _ = validate_bundle_output_path(&final_bundle, cas_dir, &forbidden)?;
    let (_guard, staged) = create_private_bundle_stage_dir(&canon_parent)?;
    let r = verify_bundle_snapshot_roundtrip(
        &store,
        &ledger,
        &GitBorderAdapter::new(),
        &project,
        &staged,
    )
    .map_err(|e| format!("verify-bundle roundtrip failed: {e}"))?;
    let meta = fs::symlink_metadata(&staged)
        .map_err(|e| format!("stat staged bundle {}: {e}", staged.display()))?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(format!(
            "staged bundle path is not a regular file: {}",
            staged.display()
        ));
    }
    publish_bundle_create_new(&staged, &final_bundle)?;
    let refs: BTreeMap<_, _> = r
        .refs_verified
        .iter()
        .map(|(k, (s, o))| {
            (
                k.clone(),
                json!({ "snapshot": s.to_string(), "git_oid": o.to_hex() }),
            )
        })
        .collect();
    let large: Vec<_> = r
        .local_only_large_files
        .iter()
        .map(large_file_json)
        .collect();
    let missing: Vec<_> = r
        .missing_local_only_large_files
        .iter()
        .map(large_file_json)
        .collect();
    let bundle_s = final_bundle.to_string_lossy();
    let payload = json!({
        "schema_version": 1, "action": "verify_bundle", "ok": true, "project": r.project,
        "cas_dir": cas_dir.to_string_lossy(), "bundle_path": bundle_s,
        "bundle_bytes": r.bundle_bytes, "snapshots_verified": r.snapshots_verified,
        "refs_verified_count": refs.len(), "refs_verified": refs,
        "local_only_large_files": large, "missing_local_only_large_files": missing,
    });
    let human = format!(
        "spawn storage verify-bundle: PASS project={} bundle={bundle_s} bytes={} snapshots_verified={} refs_verified={} local_only_large_files={} missing_local_only_large_files={}",
        r.project,
        r.bundle_bytes,
        r.snapshots_verified,
        refs.len(),
        large.len(),
        missing.len()
    );
    emit_report(as_json, &payload, &human)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> DirGuard {
        let d = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "spawn-d6-ops-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        DirGuard(d)
    }

    #[test]
    fn storage_subcommands_parse_pure_d6_and_refuse_retired_cutover() {
        let dir = temp_dir("parse");
        let cas = dir.0.join("cas");
        fs::create_dir_all(&cas).unwrap();
        let cas_s = cas.to_string_lossy().into_owned();
        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        assert!(
            parse_storage_command(&args(&["cutover"]))
                .unwrap_err()
                .contains("unknown storage subcommand")
        );
        let rec = parse_storage_command(&args(&[
            "reconcile",
            "--cas-dir",
            &cas_s,
            "--reason",
            "restore",
            "--json",
        ]))
        .unwrap();
        assert!(matches!(
            rec,
            StorageCommand::Reconcile { ref reason_prefix, json: true, .. } if reason_prefix == "restore"
        ));
        assert!(
            parse_storage_command(&args(&["gc", "--cas-dir", &cas_s, "--grace-secs", "0"]))
                .unwrap_err()
                .contains("at least 1")
        );
        let in_cas = cas.join("out.bundle").to_string_lossy().into_owned();
        assert!(
            parse_storage_command(&args(&[
                "verify-bundle",
                "--cas-dir",
                &cas_s,
                "--bundle",
                &in_cas,
                "--project",
                "p1"
            ]))
            .unwrap_err()
            .contains("inside CAS directory")
        );
        #[cfg(unix)]
        {
            let real = dir.0.join("real");
            fs::create_dir_all(&real).unwrap();
            let sym = dir.0.join("sym-cas");
            symlink(&real, &sym).unwrap();
            assert!(
                parse_storage_command(&args(&["reconcile", "--cas-dir", &sym.to_string_lossy()]))
                    .unwrap_err()
                    .contains("must not be a symlink")
            );
        }
    }

    #[test]
    fn ensure_store_gc_fence_bound_binds_fresh_cas_and_fails_closed_on_wrong_db() {
        let dir = temp_dir("fence");
        let cas = CasMerkleStore::open(dir.0.join("cas")).unwrap();
        let schema_a = spawn_postgres::testing::TestSchema::new("d6_ops_fence_a");
        let pg_a = schema_a.store();
        assert_eq!(
            ensure_store_gc_fence_bound(&cas, &pg_a)
                .unwrap()
                .binding
                .schema_name,
            schema_a.name()
        );
        ensure_store_gc_fence_bound(&cas, &pg_a).unwrap();
        let schema_b = spawn_postgres::testing::TestSchema::new("d6_ops_fence_b");
        let pg_b = schema_b.store();
        let err = ensure_store_gc_fence_bound(&cas, &pg_b).unwrap_err();
        assert!(
            err.contains("GC fence") || err.contains("mismatch"),
            "{err}"
        );
    }

    #[test]
    fn ensure_store_gc_fence_bound_reconciles_journal_ahead_of_pg_and_preserves_fail_closed_gc() {
        let dir = temp_dir("fence-reconcile");
        let cas = CasMerkleStore::open(dir.0.join("cas")).unwrap();
        let schema = spawn_postgres::testing::TestSchema::new("d6_ops_fence_reconcile");
        let pg = schema.store();
        ensure_store_gc_fence_bound(&cas, &pg).unwrap();

        // Publish one commit into CAS + an in-memory ledger so `refs.journal` advances to
        // seq=1 while `pg` is still at seq=0.
        let (blob, size) = cas.put_bytes_blob(b"hello\n").unwrap();
        let tree_obj = spawn_cas::Tree {
            entries: vec![spawn_cas::TreeEntry {
                name: b"hello.txt".to_vec(),
                kind: spawn_cas::TreeEntryKind::File,
                id: blob.as_bytes(),
                size,
            }],
        };
        let tree = cas.put_tree_cached(&tree_obj).unwrap();
        let commit_body = spawn_host::format_commit_body(
            "test <test@example.com> 1 +0000",
            "test <test@example.com> 1 +0000",
            "init\n",
        );
        cas.publish_snapshot(
            &spawn_host::InMemoryRefLedger::default(),
            &spawn_host::PublishRequest {
                project: "proj",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: None,
                tree: &tree,
                parents: &[],
                created_at_ms: 1,
                commit_body: &commit_body,
                reason: "test",
                landing_task_id: None,
            },
        )
        .unwrap();

        // Strict GC check must still fail closed before reconciliation.
        let Err(err) = open_bound_cas(&dir.0.join("cas"), &pg, "gc", true) else {
            panic!("expected strict GC fence check to fail closed");
        };
        assert!(err.contains("trails refs.journal"), "{err}");

        // Workspace open (`ensure_store_gc_fence_bound`) catches up PG ref log first and succeeds.
        let status = ensure_store_gc_fence_bound(&cas, &pg).unwrap();
        assert!(status.pg_latest_ref_seq >= 1);
        assert_eq!(status.journal_latest_seq, 1);

        // Now strict GC check passes as well because PG caught up.
        assert!(open_bound_cas(&dir.0.join("cas"), &pg, "gc", true).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn walk_bundle_allows_exempted_system_symlink_parent_and_rejects_non_dir_or_user_symlink() {
        let dir = temp_dir("syslink");
        let real_root = dir.0.join("private_tmp");
        fs::create_dir_all(real_root.join("sub")).unwrap();
        let sys_link_dir = dir.0.join("fake_tmp");
        symlink(&real_root, &sys_link_dir).unwrap();
        let ok_bundle = sys_link_dir.join("sub/out.bundle");
        assert_eq!(
            walk_bundle_components_no_symlink_with(&ok_bundle, |p| p == sys_link_dir).unwrap(),
            ok_bundle
        );
        assert!(
            walk_bundle_components_no_symlink_with(&ok_bundle, |_| false)
                .unwrap_err()
                .contains("must not traverse or point to a symlink")
        );

        let plain_file = dir.0.join("plain_file");
        fs::write(&plain_file, b"not a dir").unwrap();
        let sys_link_file = dir.0.join("fake_file_tmp");
        symlink(&plain_file, &sys_link_file).unwrap();
        assert!(
            walk_bundle_components_no_symlink_with(&sys_link_file.join("out.bundle"), |p| p
                == sys_link_file)
            .unwrap_err()
            .contains("bundle parent is not a directory")
        );
    }
}

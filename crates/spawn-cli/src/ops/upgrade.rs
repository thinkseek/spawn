//! Native `spawn ops upgrade`: zero-downtime release activation, verification, and rollback.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use crate::config;

use super::controller;
use super::systemd::{
    perform_rollback, probe_health, record_deploy, resolve_role_units, restart_unit, run_sysctl,
    sync_cp_dropins, sysctl_prop, unit_active, unit_clean_stop, unit_healthy,
};
use super::upgrade_state::{
    FileLock, OpsEnv, UpgradeRole, UpgradeState, activate_release_links, apply_common_flag,
    atomic_symlink, chmod, emit_redacted, env_1, env_s, env_u, err, exists, is_dir, is_reg, is_sym,
    link_release_tag, list_release_bins, mkdir, new_update_id, next_val, now_epoch, parse_sums,
    parse_u64, prepare_web, prune_old_releases, read_upgrade_state, record_event, remove_tree,
    run_sh, sanitize, snapshot_legacy_layout, split_cmd, tar_extract, tmp_id, valid_tag,
    validate_tarball, verify_release, verify_release_dir, verify_sums,
};

const P: &str = "self-upgrade";
const DEFAULT_BASE: &str = "https://github.com/thinkseek/spawn/releases/download";
const USAGE: &str = "usage: spawn ops upgrade --role <control-plane|worker-node|unified> \
    (--version <tag> [--download] | --rollback) [options]";
const DRY_RUN: u8 = 1;
const DB_BLIND: u8 = 2;
const ALLOW_EMPTY: u8 = 4;
const SKIP_BACKUP: u8 = 8;
const SKIP_INIT_DB: u8 = 16;

#[derive(Debug, Clone)]
enum Action {
    Upgrade { version: String, download: bool },
    Rollback { reason: String },
}
#[derive(Debug, Clone)]
struct Cfg {
    env: OpsEnv,
    role: UpgradeRole,
    action: Action,
    flags: u8,
    drain_timeout: Option<u64>,
    update_id: Option<String>,
    units_override: Option<String>,
    systemd_run: Vec<String>,
    release_base: String,
    pre_backup_cmd: Option<String>,
    backup_unit: Option<String>,
    worker_settle_secs: u64,
    watch_window_secs: u64,
}
impl Cfg {
    const fn has(&self, flag: u8) -> bool {
        (self.flags & flag) != 0
    }
}

fn apply_flag(
    cfg: &mut Cfg,
    meta: &mut [String; 3],
    rb_dl: &mut [bool; 2],
    args: &[String],
    idx: &mut usize,
) -> Result<(), String> {
    let fl = args[*idx].as_str();
    match fl {
        "--unit-dir" => cfg.env.unit_dir = next_val(args, idx, fl)?.into(),
        "--role" => meta[0] = next_val(args, idx, fl)?.into(),
        "--version" => meta[1] = next_val(args, idx, fl)?.into(),
        "--download" => rb_dl[1] = true,
        "--release-base-url" => cfg.release_base = next_val(args, idx, fl)?.into(),
        "--rollback" => rb_dl[0] = true,
        "--reason" => {
            *idx += 1;
            meta[2].clone_from(args.get(*idx).ok_or("--reason needs value")?);
        }
        "--dry-run" => cfg.flags |= DRY_RUN,
        "--db-blind" => cfg.flags |= DB_BLIND,
        "--allow-no-active-units" => cfg.flags |= ALLOW_EMPTY,
        "--update-id" => cfg.update_id = Some(next_val(args, idx, fl)?.into()),
        "--systemd-run" => cfg.systemd_run = split_cmd(next_val(args, idx, fl)?),
        "--units" => cfg.units_override = Some(next_val(args, idx, fl)?.into()),
        "--verify-feature-contract" => cfg.env.probe.verify_feature_contract = true,
        "--pre-backup-cmd" => cfg.pre_backup_cmd = Some(next_val(args, idx, fl)?.into()),
        "--backup-unit" => cfg.backup_unit = Some(next_val(args, idx, fl)?.into()),
        "--skip-backup" => cfg.flags |= SKIP_BACKUP,
        "--skip-init-db" => cfg.flags |= SKIP_INIT_DB,
        "--skip-drain" => cfg.drain_timeout = None,
        "--drain-timeout" => {
            let secs = parse_u64(fl, next_val(args, idx, fl)?, 1)?;
            if cfg.drain_timeout.is_some() {
                cfg.drain_timeout = Some(secs);
            }
        }
        "--worker-settle-secs" => {
            cfg.worker_settle_secs = parse_u64(fl, next_val(args, idx, fl)?, 0)?;
        }
        "--watch-window-secs" => {
            cfg.watch_window_secs = parse_u64(fl, next_val(args, idx, fl)?, 0)?;
        }
        "-h" | "--help" => return Err(USAGE.into()),
        other => return Err(format!("unknown argument: {other}")),
    }
    Ok(())
}

fn parse_args(args: &[String]) -> Result<Cfg, String> {
    let flags = (u8::from(env_1("SPAWN_UPGRADE_DB_BLIND")) * DB_BLIND)
        | (u8::from(env_1("SPAWN_UPGRADE_ALLOW_NO_ACTIVE_UNITS")) * ALLOW_EMPTY)
        | (u8::from(env_1("SPAWN_UPGRADE_SKIP_INIT_DB")) * SKIP_INIT_DB);
    let mut cfg = Cfg {
        env: OpsEnv::from_env(),
        role: UpgradeRole::ControlPlane,
        action: Action::Rollback {
            reason: String::new(),
        },
        flags,
        drain_timeout: Some(env_u("SPAWN_UPGRADE_DRAIN_TIMEOUT_SECS", 300)),
        update_id: None,
        units_override: None,
        systemd_run: split_cmd("systemd-run --user"),
        release_base: env_s("SPAWN_UPGRADE_RELEASE_BASE", DEFAULT_BASE),
        pre_backup_cmd: config::env_value("SPAWN_UPGRADE_PRE_BACKUP_CMD"),
        backup_unit: config::env_value("SPAWN_UPGRADE_BACKUP_UNIT"),
        worker_settle_secs: env_u("SPAWN_UPGRADE_WORKER_SETTLE_SECS", 5),
        watch_window_secs: env_u("SPAWN_UPGRADE_WATCH_WINDOW_SECS", 600),
    };
    let mut meta = [String::new(), String::new(), String::new()];
    let (mut rb_dl, mut idx) = ([false; 2], 0);
    while idx < args.len() {
        if !apply_common_flag(&mut cfg.env, args, &mut idx)? {
            apply_flag(&mut cfg, &mut meta, &mut rb_dl, args, &mut idx)?;
        }
        idx += 1;
    }
    cfg.role = UpgradeRole::parse(&meta[0])?;
    let [rb, dl] = rb_dl;
    ensure!(!(rb && dl), "cannot combine --rollback with --download");
    ensure!(
        !rb || meta[1].is_empty(),
        "cannot combine --rollback with --version"
    );
    ensure!(
        rb || !meta[1].is_empty(),
        "give --version <tag> or --rollback"
    );
    if let Some(ref uid) = cfg.update_id {
        let ok = uid
            .chars()
            .all(|x| x.is_ascii_alphanumeric() || "._-".contains(x));
        ensure!(!uid.is_empty() && uid.len() <= 64 && ok, "bad --update-id");
    }
    cfg.action = if rb {
        let r = if meta[2].is_empty() {
            "manual --rollback".into()
        } else {
            std::mem::take(&mut meta[2])
        };
        Action::Rollback { reason: r }
    } else {
        Action::Upgrade {
            version: std::mem::take(&mut meta[1]),
            download: dl,
        }
    };
    Ok(cfg)
}

fn maybe_handoff(cfg: &Cfg, uid: &str, orig_args: &[String]) -> Result<Option<i32>, String> {
    fn pick(l: &str) -> Option<&str> {
        l.strip_prefix("0::")
            .or_else(|| l.split_once(":name=systemd:").map(|(_, r)| r))
    }
    let Ok(cg_raw) = fs::read_to_string("/proc/self/cgroup") else {
        return Ok(None);
    };
    let Some(cg) = cg_raw
        .lines()
        .filter_map(pick)
        .next_back()
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let units = resolve_role_units(&cfg.env, cfg.role, cfg.units_override.as_deref(), false);
    let Some(host) = units.into_iter().find(|u| {
        sysctl_prop(&cfg.env, "ControlGroup", u)
            .is_some_and(|g| !g.is_empty() && (cg == g || cg.starts_with(&format!("{g}/"))))
    }) else {
        return Ok(None);
    };
    let exe = std::env::current_exe().map_err(err("current_exe"))?;
    let unit = format!("spawn-self-upgrade-{uid}");
    let ldir = cfg.env.rsi_dir.join("upgrade-logs");
    mkdir(&ldir)?;
    let log = ldir.join(format!("{uid}.log"));
    let (prog, base) = cfg.systemd_run.split_first().ok_or("empty --systemd-run")?;
    let mut cmd = Command::new(prog);
    let so = format!("StandardOutput=append:{}", log.display());
    let se = format!("StandardError=append:{}", log.display());
    cmd.args(base)
        .args(["--collect", "--wait", "--quiet", "--unit", &unit]);
    cmd.args(["-p", &so, "-p", &se]);
    for key in config::process_var_keys() {
        let name = key.to_string_lossy();
        let keep = name.starts_with("SPAWN_")
            || matches!(
                name.as_ref(),
                "HOME" | "PATH" | "TMPDIR" | "XDG_CONFIG_HOME" | "XDG_RUNTIME_DIR"
            );
        if keep {
            cmd.arg(format!("--setenv={name}"));
        }
    }
    say!(P, "impact: inside {host}; handing off to {unit}");
    cmd.arg("--")
        .arg(&exe)
        .args(["ops", "upgrade"])
        .args(orig_args)
        .args(["--update-id", uid]);
    Ok(Some(
        cmd.status()
            .map_err(err("systemd-run"))?
            .code()
            .unwrap_or(1),
    ))
}

fn curl_dl(curl: &[String], url: &str, dest: &Path, max_t: &str) -> Result<(), String> {
    let (prog, base) = curl.split_first().ok_or("empty curl")?;
    let mut cmd = Command::new(prog);
    cmd.args(base)
        .args(["-fsSL", "--retry", "3", "--max-time", max_t]);
    cmd.args(["--speed-limit", "32768", "--speed-time", "60", "-o"])
        .arg(dest)
        .arg(url);
    let ok = cmd.status().map_err(err(prog))?.success();
    ensure!(ok, "download failed for {url}");
    Ok(())
}

pub(crate) fn stage_release_download(
    rsi: &Path,
    tag: &str,
    base_url: &str,
    curl: &[String],
    arch: &str,
) -> Result<PathBuf, String> {
    ensure!(valid_tag(tag), "invalid release tag '{tag}'");
    let base = format!("{}/{tag}", base_url.trim_end_matches('/'));
    let stage = rsi.join(format!(".download-stage-{tag}.{}", tmp_id()));
    let _ = remove_tree(&stage);
    mkdir(&stage)?;
    let fetched = (|| -> Result<(), String> {
        if arch == "aarch64" {
            let dl = stage.join(".dl");
            mkdir(&dl)?;
            let sums = dl.join("SHA256SUMS.aarch64");
            let tar = dl.join("spawn-linux-aarch64.tar.gz");
            curl_dl(curl, &format!("{base}/SHA256SUMS.aarch64"), &sums, "120")?;
            curl_dl(
                curl,
                &format!("{base}/spawn-linux-aarch64.tar.gz"),
                &tar,
                "600",
            )?;
            verify_sums(&dl, &sums)?;
            validate_tarball(&tar)?;
            ensure!(tar_extract(&tar, &stage)?, "extract aarch64 failed");
            let _ = remove_tree(&dl);
        } else {
            let sums = stage.join("SHA256SUMS");
            curl_dl(curl, &format!("{base}/SHA256SUMS"), &sums, "120")?;
            let entries = parse_sums(&sums, true)?;
            ensure!(!entries.is_empty(), "downloaded SHA256SUMS empty");
            for (_, rel) in &entries {
                let target = stage.join(rel);
                if let Some(par) = target.parent() {
                    mkdir(par)?;
                }
                curl_dl(curl, &format!("{base}/{rel}"), &target, "600")?;
            }
            verify_sums(&stage, &sums)?;
        }
        for bin in "spawn,spawn-hc,spawn-node-gateway,spawn-node".split(',') {
            let path = stage.join(bin);
            if is_reg(&path) {
                chmod(&path, 0o755)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = fetched {
        let _ = remove_tree(&stage);
        return Err(e);
    }
    Ok(stage)
}

fn publish_staged_release(rsi: &Path, tag: &str, stage: &Path) -> Result<(), String> {
    let rels = rsi.join("releases");
    mkdir(&rels)?;
    let dest = rels.join(tag);
    let backup = exists(&dest).then(|| rsi.join(format!(".replace-{tag}.{}", tmp_id())));
    if let Some(ref bak) = backup {
        fs::rename(&dest, bak).map_err(|e| {
            let _ = remove_tree(stage);
            format!("stage backup for {tag}: {e}")
        })?;
    }
    if let Err(e) = fs::rename(stage, &dest) {
        if let Some(ref bak) = backup {
            let _ = fs::rename(bak, &dest);
        }
        let _ = remove_tree(stage);
        return Err(format!("install release {tag}: {e}"));
    }
    if let Some(ref bak) = backup {
        let _ = remove_tree(bak);
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn download_release(
    rsi: &Path,
    tag: &str,
    base_url: &str,
    curl: &[String],
    arch: &str,
) -> Result<(), String> {
    let stage = stage_release_download(rsi, tag, base_url, curl, arch)?;
    publish_staged_release(rsi, tag, &stage)
}

fn assert_db_blind(cfg: &Cfg, units: &[String]) -> Result<(), String> {
    if !cfg.has(DB_BLIND) {
        return Ok(());
    }
    let cp_ok = !cfg.role.has_cp() || cfg.has(SKIP_INIT_DB);
    ensure!(cp_ok, "--db-blind needs --skip-init-db on CP");
    for unit in units {
        let mut text = sysctl_prop(&cfg.env, "ExecStartPre", unit)
            .ok_or_else(|| format!("--db-blind inspect {unit} failed"))?;
        for prop in ["FragmentPath", "DropInPaths"] {
            for path in sysctl_prop(&cfg.env, prop, unit)
                .unwrap_or_default()
                .split_whitespace()
            {
                for line in fs::read_to_string(path).unwrap_or_default().lines() {
                    if line.trim_start().starts_with("ExecStartPre") {
                        text.push('\n');
                        text.push_str(line);
                    }
                }
            }
        }
        let is_sep = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-');
        ensure!(
            !text.split(is_sep).any(|w| w == "init-db"),
            "--db-blind refuses {unit}: init-db"
        );
    }
    Ok(())
}

fn run_pre_backup(cfg: &Cfg) -> Result<(), String> {
    if cfg.has(SKIP_BACKUP) {
        return Ok(());
    }
    if let Some(ref cmd) = cfg.pre_backup_cmd {
        say!(P, "running pre-upgrade backup hook");
        let out = run_sh(cmd)?;
        emit_redacted(&out, true);
        ensure!(out.status.success(), "pre-upgrade backup command failed");
    } else if let Some(ref unit) = cfg.backup_unit {
        say!(P, "starting backup unit {unit}");
        let out = run_sysctl(&cfg.env, &["start", unit])?;
        emit_redacted(&out, true);
        ensure!(out.status.success(), "backup unit {unit} failed");
    }
    Ok(())
}

fn drain_worker(cfg: &Cfg, units: &[String]) -> Result<Vec<String>, String> {
    let Some(to) = cfg.drain_timeout else {
        return Ok(Vec::new());
    };
    if !env_1("SPAWN_UPGRADE_DRAIN_ALWAYS") && !unit_active(&cfg.env, "spawn-integrate.service") {
        return Ok(Vec::new());
    }
    say!(P, "draining spawn-integrate (timeout={to}s)");
    let tos = to.to_string();
    let mut cmd = Command::new("timeout");
    cmd.args(["--kill-after=30", &tos]);
    if let Some(hook) = config::env_value("SPAWN_UPGRADE_DRAIN_CMD") {
        cmd.args(["bash", "-c", &hook]);
    } else {
        let bin = cfg.env.rsi_dir.join("bin/spawn");
        let ok =
            fs::metadata(&bin).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0);
        ensure!(ok, "no bin/spawn");
        cmd.arg(&bin).args(["integrate", "--drain"]);
    }
    let out = cmd.output().map_err(err("drain"))?;
    emit_redacted(&out, true);
    ensure!(out.status.success(), "spawn integrate --drain failed");
    let svc = "spawn-integrate.service";
    if cfg.role.has_wk() && units.iter().any(|u| u == svc) {
        let ok = run_sysctl(&cfg.env, &["stop", svc])?.status.success();
        ensure!(ok, "systemctl stop {svc} failed");
        return Ok(vec![svc.into()]);
    }
    Ok(Vec::new())
}

fn run_init_db(cfg: &Cfg) -> Result<(), String> {
    if !cfg.role.has_cp() || cfg.has(SKIP_INIT_DB) {
        return Ok(());
    }
    say!(P, "running schema migration check (spawn init-db)");
    let (out, out_too) = if let Some(cmd) = config::env_value("SPAWN_UPGRADE_INIT_DB_CMD") {
        (run_sh(&cmd)?, true)
    } else {
        let bin = cfg.env.rsi_dir.join("bin/spawn");
        (
            Command::new(bin)
                .arg("init-db")
                .output()
                .map_err(err("init-db"))?,
            false,
        )
    };
    emit_redacted(&out, out_too);
    ensure!(out.status.success(), "spawn init-db failed");
    Ok(())
}

fn verify_settle(cfg: &Cfg, units: &[String]) -> Result<(), String> {
    if !cfg.role.has_wk() || cfg.worker_settle_secs == 0 || units.is_empty() {
        return Ok(());
    }
    say!(
        P,
        "verifying worker stability ({}s)",
        cfg.worker_settle_secs
    );
    for tick in 1..=cfg.worker_settle_secs {
        thread::sleep(Duration::from_secs(1));
        for unit in units {
            unit_healthy(&cfg.env, unit)
                .map_err(|e| format!("settle {tick}/{}s: {e}", cfg.worker_settle_secs))?;
        }
        if let Some(ref cmd) = cfg.env.probe.health_cmd {
            let ok = run_sh(cmd).is_ok_and(|o| o.status.success());
            ensure!(
                ok,
                "settle {tick}/{}s: health_cmd failed",
                cfg.worker_settle_secs
            );
        }
    }
    Ok(())
}

fn resolve_units(cfg: &Cfg, is_rb: bool) -> Vec<String> {
    let mut units = if !is_rb {
        resolve_role_units(&cfg.env, cfg.role, cfg.units_override.as_deref(), true)
    } else if cfg.units_override.is_some() {
        resolve_role_units(&cfg.env, cfg.role, cfg.units_override.as_deref(), false)
    } else if let Ok(Some(st)) = read_upgrade_state(&cfg.env.rsi_dir)
        && !st.units.is_empty()
    {
        st.units
    } else {
        resolve_role_units(&cfg.env, cfg.role, None, false)
    };
    if is_rb {
        units.retain(|u| !unit_clean_stop(&cfg.env, u));
    }
    units
}

pub(crate) fn run(args: &[String]) -> i32 {
    let cfg = match parse_args(args) {
        Ok(c) => c,
        Err(msg) => {
            warn!(P, "{msg}");
            return 2;
        }
    };
    match run_inner(&cfg, args) {
        Ok(code) => code,
        Err(msg) => {
            warn!(P, "refused: {msg}");
            1
        }
    }
}

fn run_inner(cfg: &Cfg, args: &[String]) -> Result<i32, String> {
    let rsi = &cfg.env.rsi_dir;
    ensure!(is_dir(rsi), "rsi dir not found: {}", rsi.display());
    let uid = cfg.update_id.clone().unwrap_or_else(new_update_id);
    if !cfg.has(DRY_RUN)
        && let Some(code) = maybe_handoff(cfg, &uid, args)?
    {
        return Ok(code);
    }
    let Some(_lock) = FileLock::acquire(&rsi.join("self-upgrade.lock"), false)? else {
        return Err("self-upgrade.lock held".into());
    };
    let is_rb = matches!(cfg.action, Action::Rollback { .. });
    let units = resolve_units(cfg, is_rb);
    let ok_u = is_rb || !units.is_empty() || cfg.has(ALLOW_EMPTY);
    ensure!(ok_u, "no active units for {}", cfg.role.as_str());
    assert_db_blind(cfg, &units)?;
    match &cfg.action {
        Action::Rollback { reason } => {
            let cur = link_release_tag(&rsi.join("current")).unwrap_or_else(|| "none".into());
            let prev = link_release_tag(&rsi.join("previous")).ok_or("no previous symlink")?;
            verify_release(rsi, &prev, cfg.role)?;
            if cfg.has(DRY_RUN) {
                say!(P, "dry-run ok: rollback {cur} -> {prev}");
                return Ok(0);
            }
            let ok = perform_rollback(
                &cfg.env,
                P,
                &uid,
                (&cur, &prev),
                cfg.role,
                reason,
                (&units, &[]),
            );
            Ok(if ok.is_ok() { 0 } else { 4 })
        }
        Action::Upgrade { version, download } => {
            if *download {
                let arch = std::env::consts::ARCH;
                let stage = stage_release_download(
                    rsi,
                    version,
                    &cfg.release_base,
                    &cfg.env.probe.curl_cmd,
                    arch,
                )?;
                if let Err(e) = verify_release_dir(&stage, cfg.role) {
                    let _ = remove_tree(&stage);
                    return Err(e);
                }
                if cfg.has(DRY_RUN) {
                    let _ = remove_tree(&stage);
                    say!(P, "dry-run ok: verified {version} ({})", cfg.role.as_str());
                    return Ok(0);
                }
                publish_staged_release(rsi, version, &stage)?;
            } else {
                verify_release(rsi, version, cfg.role)?;
                if cfg.has(DRY_RUN) {
                    say!(P, "dry-run ok: verified {version} ({})", cfg.role.as_str());
                    return Ok(0);
                }
            }
            let (cur_link, prev_link) = precheck_upgrade_links(rsi, version)?;
            prepare_web(rsi, version)?;
            let legacy_snap = if exists(&cur_link) {
                None
            } else {
                snapshot_legacy_layout(rsi, now_epoch())?
            };
            if let Some(ref snap_tag) = legacy_snap {
                atomic_symlink(&format!("releases/{snap_tag}"), &prev_link)?;
            }
            run_pre_backup(cfg)?;
            let upgrade_stopped = if cfg.role.has_wk() {
                drain_worker(cfg, &units)?
            } else {
                Vec::new()
            };
            let cur = link_release_tag(&cur_link);
            let prev = link_release_tag(&prev_link);
            activate_and_verify(
                cfg,
                &uid,
                version,
                cur.as_deref(),
                prev.as_deref(),
                &units,
                &upgrade_stopped,
            )
        }
    }
}

fn precheck_upgrade_links(rsi: &Path, ver: &str) -> Result<(PathBuf, PathBuf), String> {
    let (cur, prev, bdir) = (rsi.join("current"), rsi.join("previous"), rsi.join("bin"));
    ensure!(!exists(&cur) || is_sym(&cur), "current is not a symlink");
    ensure!(!exists(&prev) || is_sym(&prev), "previous is not a symlink");
    ensure!(!exists(&bdir) || is_dir(&bdir), "bin is not a directory");
    for b in list_release_bins(&rsi.join("releases").join(ver))? {
        ensure!(!is_dir(&bdir.join(&b)), "bin/{b} is a directory");
    }
    Ok((cur, prev))
}

fn activate_and_verify(
    cfg: &Cfg,
    uid: &str,
    ver: &str,
    cur: Option<&str>,
    prev: Option<&str>,
    units: &[String],
    upgrade_stopped: &[String],
) -> Result<i32, String> {
    let rsi = &cfg.env.rsi_dir;
    let (sep, from) = (now_epoch(), cur.unwrap_or("none"));
    let prev_s = match cur {
        Some(t) if t != ver && is_dir(&rsi.join("releases").join(t)) => t,
        _ => prev
            .filter(|t| is_dir(&rsi.join("releases").join(t)))
            .or_else(|| cur.filter(|t| is_dir(&rsi.join("releases").join(t))))
            .unwrap_or(""),
    };
    let write_ph = |status: &str, wu: u64, sr: &str, ar: &str| {
        let mut st = UpgradeState::make(uid, status, cfg.role, (ver, prev_s), sep, units);
        st.watch_window_until = wu;
        st.reason = sanitize(sr);
        record_event(rsi, &st, P, (from, ver), ar)
    };
    say!(
        P,
        "impact: update_id={uid} role={} {from} -> {ver} ({} units)",
        cfg.role.as_str(),
        units.len()
    );
    let msg = format!("activating {ver}");
    if let Err(e) = write_ph("upgrading", 0, &msg, &msg) {
        for u in upgrade_stopped {
            if let Err(re) = restart_unit(&cfg.env, u) {
                warn!(P, "restore {u}: {re}");
            }
        }
        return Err(e);
    }
    let tmsg = format!("trial of {ver} prepared");
    let pr = &cfg.env.probe;
    let post = activate_release_links(rsi, ver, true)
        .and_then(|()| write_ph("trial_prepared", 0, &tmsg, &tmsg))
        .and_then(|()| sync_cp_dropins(&cfg.env, ver, cfg.role, units.len()))
        .and_then(|()| run_init_db(cfg))
        .and_then(|()| units.iter().try_for_each(|u| restart_unit(&cfg.env, u)))
        .and_then(|()| probe_health(&cfg.env, cfg.role, units, pr.retries, pr.interval_secs, ver))
        .and_then(|()| verify_settle(cfg, units));
    if let Err(why) = post {
        let ok = perform_rollback(
            &cfg.env,
            P,
            uid,
            (ver, prev_s),
            cfg.role,
            &why,
            (units, upgrade_stopped),
        );
        return Ok(if ok.is_ok() { 3 } else { 4 });
    }
    let wu = now_epoch().saturating_add(cfg.watch_window_secs);
    let (sr, ar) = if units.is_empty() {
        ("staged (0 active units)", "staged (0 active units)")
    } else {
        ("", "verified healthy")
    };
    write_ph("active", wu, sr, ar)?;
    say!(
        P,
        "upgrade active: role={} current={ver} watch_until={wu}",
        cfg.role.as_str()
    );
    record_deploy(rsi, ver, cfg.role, &format!("self-upgrade {ver}"));
    match prune_old_releases(rsi, &[ver, prev_s]) {
        Ok(p) if !p.is_empty() => say!(P, "pruned {} release(s): {}", p.len(), p.join(" ")),
        Err(e) => warn!(P, "prune failed: {e}"),
        Ok(_) => {}
    }
    if cfg.role.has_wk()
        && let Err(e) = controller::sync_spawn(rsi)
    {
        warn!(P, "controller sync: {e}");
    }
    Ok(0)
}

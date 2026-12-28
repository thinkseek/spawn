//! Native `spawn ops watchdog`: post-upgrade health monitor and threshold rollback.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config;

use super::systemd::{
    canon_unit, perform_rollback, probe_health, resolve_role_units, unit_clean_stop,
};
use super::upgrade_state::{
    FileLock, OpsEnv, UpgradeRole, UpgradeState, append_audit, apply_common_flag, env_1, env_u,
    exists, is_dir, is_reg, is_sym, link_release_tag, list_release_bins, next_val, now_epoch,
    parse_u64, read_upgrade_state, record_event, write_upgrade_state,
};

const W: &str = "upgrade-watchdog";
const USAGE: &str =
    "usage: spawn ops watchdog [--rsi-dir <dir>] [--failure-threshold <N>] [--always-watch]";

#[derive(Debug, Clone)]
pub(crate) struct WatchdogConfig {
    pub(crate) env: OpsEnv,
    pub(crate) failure_threshold: u32,
    pub(crate) always_watch: bool,
    pub(crate) role_override: Option<UpgradeRole>,
    pub(crate) units_override: Option<String>,
}

fn parse_args(args: &[String]) -> Result<WatchdogConfig, String> {
    let mut env = OpsEnv::from_env();
    env.probe.retries = u32::try_from(env_u("SPAWN_UPGRADE_PROBE_RETRIES", 3)).unwrap_or(3);
    env.probe.truth_url = config::env_value("SPAWN_WATCHDOG_TRUTH_URL").unwrap_or_default();
    if env.probe.serve_token_file.is_none() {
        let tf = config::env_value("SPAWN_WATCHDOG_SERVE_TOKEN_FILE");
        env.probe.serve_token_file = tf.map(PathBuf::from);
    }
    let mut ft = u32::try_from(env_u("SPAWN_WATCHDOG_FAILURE_THRESHOLD", 3)).unwrap_or(3);
    let mut always = env_1("SPAWN_WATCHDOG_ALWAYS");
    let (mut role_ov, mut units_ov, mut idx) = (None, None, 0);
    while idx < args.len() {
        let fl = args[idx].as_str();
        if !apply_common_flag(&mut env, args, &mut idx)? {
            match fl {
                "--failure-threshold" => {
                    let n = parse_u64(fl, next_val(args, &mut idx, fl)?, 1)?;
                    ft = u32::try_from(n).unwrap_or(u32::MAX);
                }
                "--always-watch" => always = true,
                "--role" => role_ov = Some(UpgradeRole::parse(next_val(args, &mut idx, fl)?)?),
                "--units" => units_ov = Some(next_val(args, &mut idx, fl)?.into()),
                "--truth-url" => env.probe.truth_url = next_val(args, &mut idx, fl)?.into(),
                "-h" | "--help" => return Err(USAGE.into()),
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        idx += 1;
    }
    ensure!(ft >= 1, "--failure-threshold must be >= 1");
    Ok(WatchdogConfig {
        env,
        failure_threshold: ft,
        always_watch: always,
        role_override: role_ov,
        units_override: units_ov,
    })
}

pub(crate) fn deployment_is_superseded(rsi: &Path, tag: &str, role: UpgradeRole) -> bool {
    if tag.is_empty() || link_release_tag(&rsi.join("current")).as_deref() != Some(tag) {
        return true;
    }
    let rel = rsi.join("releases").join(tag);
    let Some(canon) = fs::canonicalize(&rel).ok().filter(|p| p.is_dir()) else {
        return true;
    };
    let ok_l = |p: &Path, w: &Path| is_sym(p) && fs::canonicalize(p).ok().as_deref() == Some(w);
    let Ok(bins) = list_release_bins(&rel) else {
        return true;
    };
    if !ok_l(&rsi.join("bin/spawn"), &canon.join("spawn")) {
        return true;
    }
    if bins.iter().any(|b| {
        let bp = rsi.join("bin").join(b);
        exists(&bp) && !ok_l(&bp, &canon.join(b))
    }) {
        return true;
    }
    let wl = rsi.join("web");
    if role.has_cp() && exists(&wl) {
        let ex = rsi.join("web-extracted").join(tag);
        let tgt = if is_reg(&rel.join("web.tar.gz")) && is_dir(&ex) {
            Some(ex)
        } else if is_dir(&rel.join("web/dist")) {
            Some(rel.join("web/dist"))
        } else if is_dir(&rel.join("web")) {
            Some(rel.join("web"))
        } else {
            None
        };
        if !tgt
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|w| ok_l(&wl, &w))
        {
            return true;
        }
    }
    false
}

pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    match parse_args(args) {
        Ok(cfg) => run_tick(&cfg),
        Err(msg) => {
            warn!(W, "{msg}");
            Ok(2)
        }
    }
}

fn load_active(cfg: &WatchdogConfig) -> Option<(UpgradeState, UpgradeRole, Vec<String>)> {
    let st = match read_upgrade_state(&cfg.env.rsi_dir) {
        Ok(Some(s)) if s.status == "active" => s,
        Ok(_) => return None,
        Err(e) => {
            warn!(W, "unreadable state: {e}");
            return None;
        }
    };
    let Some(role) = cfg
        .role_override
        .or_else(|| UpgradeRole::parse(&st.role).ok())
    else {
        warn!(W, "bad role '{}'", st.role);
        return None;
    };
    let units = if cfg.units_override.is_some() || st.units.is_empty() {
        resolve_role_units(&cfg.env, role, cfg.units_override.as_deref(), false)
    } else {
        let mut out = Vec::new();
        for u in &st.units {
            let c = canon_unit(u);
            if !out.contains(&c) {
                out.push(c);
            }
        }
        out
    };
    Some((st, role, units))
}

pub(crate) fn run_tick(cfg: &WatchdogConfig) -> Result<i32, String> {
    let rsi = &cfg.env.rsi_dir;
    if !is_dir(rsi) {
        return Ok(0);
    }
    let Some(_lock) = FileLock::acquire(&rsi.join("self-upgrade.lock"), false)? else {
        say!(W, "upgrade lock held; skipping");
        return Ok(0);
    };
    let Some((st, role, units)) = load_active(cfg) else {
        return Ok(0);
    };
    if deployment_is_superseded(rsi, &st.current_version, role) {
        let cur = if st.current_version.is_empty() {
            "unknown"
        } else {
            &st.current_version
        };
        let ver = if st.current_version.is_empty() {
            "none"
        } else {
            &st.current_version
        };
        let why = format!("superseded by external deployment for {cur}");
        let mut next = st.touch("superseded", role, 0, &units, &why);
        next.watch_window_until = 0;
        record_event(rsi, &next, "watchdog", (ver, ver), &why)?;
        say!(W, "{why}");
        return Ok(0);
    }
    if !cfg.always_watch && now_epoch() > st.watch_window_until {
        return Ok(0);
    }
    let cur = link_release_tag(&rsi.join("current")).unwrap_or_else(|| st.current_version.clone());
    let prev =
        link_release_tag(&rsi.join("previous")).unwrap_or_else(|| st.previous_version.clone());
    if prev.is_empty() || prev == cur || !is_dir(&rsi.join("releases").join(&prev)) {
        warn!(W, "no valid previous release for {cur}");
        return Ok(0);
    }
    let mut wu = units.clone();
    wu.retain(|u| !unit_clean_stop(&cfg.env, u));
    let probe = if wu.is_empty() {
        Ok(())
    } else {
        probe_health(&cfg.env, role, &wu, 1, 0, &cur)
    };
    let Err(why) = probe else {
        if st.consecutive_failures > 0 {
            let mut next = st.touch("active", role, 0, &units, "");
            (next.current_version, next.previous_version) = (cur.clone(), prev);
            write_upgrade_state(rsi, &next)?;
            if !wu.is_empty() {
                say!(W, "recovered ({cur}); failures=0");
            }
        }
        return Ok(0);
    };
    let nf = st.consecutive_failures.saturating_add(1);
    if nf < cfg.failure_threshold {
        let mut next = st.touch("active", role, nf, &units, &why);
        (next.current_version, next.previous_version) = (cur.clone(), prev);
        write_upgrade_state(rsi, &next)?;
        let msg = format!("failure {nf}/{}: {why}", cfg.failure_threshold);
        append_audit(rsi, &next, "watchdog", "probe_failed", (&cur, &cur), &msg)?;
        warn!(
            W,
            "health failed ({nf}/{}) for {cur}: {why}", cfg.failure_threshold
        );
        return Ok(0);
    }
    let rb_why = format!("watchdog threshold ({nf}/{}): {why}", cfg.failure_threshold);
    let ok = perform_rollback(
        &cfg.env,
        "watchdog",
        &st.update_id,
        (&cur, &prev),
        role,
        &rb_why,
        (&wu, &[]),
    );
    Ok(if ok.is_ok() { 0 } else { 4 })
}

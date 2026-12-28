//! Systemd unit management, health & feature-contract probes, rollback, and deploy recording.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::config;

use super::upgrade_state::{
    OpsEnv, PrivateTmp, ProbeCfg, UpgradeRole, UpgradeState, activate_release_links,
    atomic_symlink, atomic_write, err, exists, is_dir, is_exec, is_hex40, is_reg, link_release_tag,
    now_epoch, parse_sums, prepare_web, record_event, run_cmd, run_sh, sanitize, valid_tag,
    validate_tarball,
};

const EXTS: &str =
    ".service,.socket,.path,.timer,.target,.mount,.automount,.swap,.slice,.scope,.device";
const SOCK_DEPS: [(&str, &str, &str); 3] = [
    ("spawn-serve.service", "spawn-serve.socket", ""),
    (
        "spawn-node-gateway.service",
        "spawn-node-gateway.socket",
        "spawn-node-gateway.path",
    ),
    ("spawn-core.service", "spawn-core.socket", ""),
];

pub(crate) fn canon_unit(unit: &str) -> String {
    if EXTS.split(',').any(|s| unit.ends_with(s)) {
        unit.into()
    } else {
        format!("{unit}.service")
    }
}
pub(crate) fn run_sysctl(env: &OpsEnv, args: &[&str]) -> Result<Output, String> {
    run_cmd(&env.systemctl, args)
}
pub(crate) fn sysctl_prop(env: &OpsEnv, prop: &str, unit: &str) -> Option<String> {
    let out = run_sysctl(env, &["show", "-p", prop, "--value", unit]).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().into())
}
pub(crate) fn unit_active(env: &OpsEnv, unit: &str) -> bool {
    run_sysctl(env, &["is-active", "--quiet", unit]).is_ok_and(|o| o.status.success())
}
pub(crate) fn unit_clean_stop(env: &OpsEnv, unit: &str) -> bool {
    sysctl_prop(env, "ActiveState", unit).as_deref() == Some("inactive")
        && sysctl_prop(env, "SubState", unit).as_deref() == Some("dead")
        && sysctl_prop(env, "Result", unit).as_deref() == Some("success")
}
pub(crate) fn restart_unit(env: &OpsEnv, unit: &str) -> Result<(), String> {
    let out = run_sysctl(env, &["restart", "--job-mode=ignore-requirements", unit])?;
    ensure!(out.status.success(), "systemctl restart {unit} failed");
    Ok(())
}
pub(crate) fn resolve_role_units(
    env: &OpsEnv,
    role: UpgradeRole,
    ov: Option<&str>,
    active: bool,
) -> Vec<String> {
    let csv = ov.map_or_else(|| role.default_units(), str::to_string);
    let mut out = Vec::new();
    for item in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let unit = canon_unit(item);
        if out.contains(&unit) || (active && !unit_active(env, &unit)) {
            continue;
        }
        let loaded = sysctl_prop(env, "LoadState", &unit).as_deref() != Some("not-found");
        if active || ov.is_some() || loaded {
            out.push(unit);
        }
    }
    out
}
fn dep_active(env: &OpsEnv, unit: &str) -> Result<bool, String> {
    let load = sysctl_prop(env, "LoadState", unit).ok_or_else(|| format!("LoadState {unit}"))?;
    if matches!(load.as_str(), "not-found" | "masked") {
        return Ok(false);
    }
    ensure!(load == "loaded", "bad LoadState '{load}' for {unit}");
    let act = sysctl_prop(env, "ActiveState", unit).filter(|s| !s.is_empty());
    Ok(act.ok_or_else(|| format!("ActiveState {unit}"))? != "inactive")
}
fn rb_restart(env: &OpsEnv, actor: &str, prev: &str, units: &[String]) -> Result<(), String> {
    for unit in units {
        let canon = canon_unit(unit);
        let mut stop = Vec::new();
        if let Some(&(_, sock, path)) = SOCK_DEPS.iter().find(|&&(svc, _, _)| svc == canon) {
            let sock_on = dep_active(env, sock)?;
            let path_on = !path.is_empty() && dep_active(env, path)?;
            if sock_on || path_on {
                if path_on {
                    stop.push(path);
                }
                stop.extend([sock, unit.as_str()]);
                warn!(actor, "rollback: stopping {} for {prev}", stop.join(" "));
            }
        }
        if !stop.is_empty() {
            let mut args = vec!["stop"];
            args.extend_from_slice(&stop);
            let ok = run_sysctl(env, &args)?.status.success();
            ensure!(ok, "systemctl stop {} failed", stop.join(" "));
        }
        restart_unit(env, unit)?;
    }
    Ok(())
}
pub(crate) fn sync_cp_dropins(
    env: &OpsEnv,
    tag: &str,
    role: UpgradeRole,
    active_n: usize,
) -> Result<(), String> {
    if !role.has_cp() {
        return Ok(());
    }
    let rel = env.rsi_dir.join("releases").join(tag);
    let raw = env.rsi_dir.to_string_lossy();
    let clean = match raw.trim_end_matches('/') {
        "" => "/",
        s => s,
    };
    let home = config::home_dir().map(|p| p.join(".local/share/spawn-rsi"));
    let hstr = home.as_ref().map(|p| p.to_string_lossy());
    let dr = if hstr.as_deref().map(|h| h.trim_end_matches('/')) == Some(clean) {
        "%h/.local/share/spawn-rsi"
    } else {
        clean
    };
    ensure!(!dr.contains(['\n', '\r']), "newline in rsi_dir");
    let sums = parse_sums(&rel.join("SHA256SUMS"), true).unwrap_or_default();
    let want = ["feature-coverage.json", "registry.json"]
        .iter()
        .all(|name| {
            let in_s = sums.iter().any(|(_, r)| r == name);
            in_s && fs::symlink_metadata(rel.join(name)).is_ok_and(|m| m.is_file() && m.len() > 0)
        });
    let mut chg = false;
    for unit in ["spawn-serve.service", "spawn-core.service"] {
        let dir = env.unit_dir.join(format!("{unit}.d"));
        let file = dir.join("50-feature-coverage-snapshot.conf");
        if want {
            let body = format!(
                "# Managed by spawn ops upgrade (--role {}).\n[Service]\n\
                 Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT={dr}/current/feature-coverage.json\n\
                 Environment=SPAWN_FEATURE_REGISTRY={dr}/current/registry.json\n",
                role.as_str()
            );
            if !is_reg(&file) || fs::read_to_string(&file).ok().as_deref() != Some(&body) {
                atomic_write(&file, &body)?;
                chg = true;
            }
        } else if exists(&file) {
            fs::remove_file(&file).map_err(err("rm drop-in"))?;
            let _ = fs::remove_dir(&dir);
            chg = true;
        }
    }
    if chg {
        let ok = run_sysctl(env, &["daemon-reload"]).is_ok_and(|o| o.status.success());
        ensure!(active_n == 0 || ok, "systemctl daemon-reload failed");
    }
    Ok(())
}
pub(crate) fn unit_healthy(env: &OpsEnv, unit: &str) -> Result<(), String> {
    ensure!(unit_active(env, unit), "unit {unit} not active");
    for (prop, want) in [
        ("ActiveState", "active"),
        ("SubState", "running"),
        ("NRestarts", "0"),
    ] {
        let got = sysctl_prop(env, prop, unit).unwrap_or_else(|| "unknown".into());
        ensure!(got == want, "unit {unit} {prop}={got} != {want}");
    }
    Ok(())
}
const MAX_TOKEN_LEN: usize = 4096;
const MAX_TOKEN_FILE_BYTES: usize = 64 * 1024;

pub(crate) fn valid_serve_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= MAX_TOKEN_LEN
        && tok
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}
pub(crate) fn parse_token_env_file(raw: &str) -> Option<String> {
    let mut found = None;
    for line in raw.lines().map(str::trim) {
        let ln = line.strip_prefix("export ").map_or(line, str::trim_start);
        let rest = ln.strip_prefix("SPAWN_SERVE_TOKEN");
        if let Some(v) = rest.and_then(|s| s.trim_start().strip_prefix('=')) {
            found = Some(v.trim().trim_matches(['"', '\'', '\r']).to_string());
        }
    }
    let tok = found.unwrap_or_else(|| raw.replace(['\r', '\n'], ""));
    valid_serve_token(&tok).then_some(tok)
}
pub(crate) fn read_token_file_checked(path: &Path) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode != 0o400 && mode != 0o600 {
        return None;
    }
    let mut raw = String::new();
    file.take(MAX_TOKEN_FILE_BYTES as u64 + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if raw.len() > MAX_TOKEN_FILE_BYTES {
        return None;
    }
    parse_token_env_file(&raw)
}
pub(crate) fn load_token(tf: Option<&Path>) -> Option<String> {
    if let Some(tok) = config::env_value("SPAWN_SERVE_TOKEN") {
        return valid_serve_token(&tok).then_some(tok);
    }
    read_token_file_checked(tf?)
}
fn curl_status(cfg: &ProbeCfg, url: &str, out: &Path, auth: bool) -> Result<String, String> {
    let (prog, base) = cfg.curl_cmd.split_first().ok_or("empty curl")?;
    let to = cfg.timeout_secs.to_string();
    let mut cmd = Command::new(prog);
    cmd.args(base)
        .args(["-sS", "--connect-timeout", &to, "--max-time", &to, "-o"])
        .arg(out);
    cmd.args(["-w", "%{http_code}"]);
    let tok = auth
        .then(|| load_token(cfg.serve_token_file.as_deref()))
        .flatten();
    if tok.is_some() {
        cmd.args(["-K", "-"]).stdin(Stdio::piped());
    }
    cmd.arg(url).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut ch = cmd.spawn().map_err(err(prog))?;
    if let (Some(t), Some(mut stdin)) = (tok, ch.stdin.take()) {
        let _ = writeln!(stdin, "header = \"Authorization: Bearer {t}\"");
    }
    let res = ch.wait_with_output().map_err(err(prog))?;
    ensure!(res.status.success(), "curl failed for {url}");
    Ok(String::from_utf8_lossy(&res.stdout).trim().into())
}
fn http_probe(cfg: &ProbeCfg, label: &str, url: &str, expect: &str) -> Result<(), String> {
    if url.is_empty() || url == "off" {
        return Ok(());
    }
    let code = curl_status(cfg, url, Path::new("/dev/null"), false)
        .map_err(|_| format!("{label} probe failed at {url}"))?;
    let ok = expect.split(',').any(|c| c.trim() == code);
    ensure!(ok, "{label} HTTP {code} (want {expect})");
    Ok(())
}
fn landings_head(rsi: &Path, tag: &str) -> Option<String> {
    let path =
        valid_tag(tag).then(|| rsi.join("releases").join(tag).join("feature-landings.json"))?;
    let raw = is_reg(&path)
        .then(|| fs::read_to_string(&path).ok())
        .flatten()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val["head"]
        .as_str()
        .filter(|h| is_hex40(h))
        .map(str::to_string)
}
fn fetch_json(cfg: &ProbeCfg, url: &str, label: &str, tmp: &Path) -> Result<Value, String> {
    let code = curl_status(cfg, url, tmp, true).map_err(|_| format!("fc: GET {label} failed"))?;
    ensure!(code == "200", "fc: GET {label} HTTP {code}");
    let raw = fs::read_to_string(tmp).map_err(err(label))?;
    serde_json::from_str(&raw).map_err(|_| format!("fc: {label} bad JSON"))
}
fn probe_fc(cfg: &ProbeCfg, want: &str) -> Result<(), String> {
    ensure!(is_hex40(want), "fc: bad head");
    let base = cfg.serve_url.trim_end_matches('/');
    let tmp = PrivateTmp::create("fc")?;
    (|| -> Result<(), String> {
        let feat = fetch_json(
            cfg,
            &format!("{base}/api/features"),
            "/api/features",
            tmp.path(),
        )?;
        let hd = feat["server_build_head"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                feat["main_landings"]["head"]
                    .as_str()
                    .filter(|s| !s.is_empty())
            });
        ensure!(
            hd == Some(want) && feat["live_anchor"].is_object(),
            "fc: head/live_anchor"
        );
        let ks = "undefined,unproven,verified,live,unverified_live_drift";
        for m in feat["missions"].as_array().ok_or("fc: missions")? {
            let ok = ks
                .split(',')
                .all(|k| m["graph"]["single_truth_counts"][k].as_u64().is_some());
            ensure!(ok, "fc: single_truth_counts");
        }
        let url = format!("{base}/api/features/truth");
        let tr = fetch_json(cfg, &url, "/api/features/truth", tmp.path())?;
        let ok = tr["snapshot_head"] == want && tr["purity"]["clean"] == true;
        ensure!(ok, "fc: truth mismatch");
        say!(
            "self-upgrade",
            "feature contract verified: head={}…",
            &want[..12]
        );
        Ok(())
    })()
}
pub(crate) fn probe_health(
    env: &OpsEnv,
    role: UpgradeRole,
    units: &[String],
    retries: u32,
    interval: u64,
    fb: &str,
) -> Result<(), String> {
    probe_health_opt(env, role, units, (retries, interval), fb, false)
}
fn probe_health_opt(
    env: &OpsEnv,
    role: UpgradeRole,
    units: &[String],
    (retries, interval): (u32, u64),
    fb: &str,
    skip_legacy_fc: bool,
) -> Result<(), String> {
    if units.is_empty() {
        return Ok(());
    }
    let serve = role.has_cp() && units.iter().any(|u| u == "spawn-serve.service");
    let gw = role.has_cp() && units.iter().any(|u| u == "spawn-node-gateway.service");
    let mut last = String::from("health probe failed");
    for n in 1..=retries.max(1) {
        match probe_once(env, role, units, (serve, gw, skip_legacy_fc), fb) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e;
                if n < retries && interval > 0 {
                    thread::sleep(Duration::from_secs(interval));
                }
            }
        }
    }
    Err(last)
}
fn probe_once(
    env: &OpsEnv,
    role: UpgradeRole,
    units: &[String],
    (serve, gw, skip_legacy_fc): (bool, bool, bool),
    fb: &str,
) -> Result<(), String> {
    for unit in units {
        unit_healthy(env, unit)?;
    }
    if role.has_cp() {
        let pr = &env.probe;
        if serve {
            http_probe(pr, "serve", &pr.serve_url, &pr.serve_expect_codes)?;
        }
        if gw {
            http_probe(
                pr,
                "node-gateway",
                &pr.gateway_url,
                &pr.gateway_expect_codes,
            )?;
        }
        if !pr.truth_url.is_empty() {
            let tmp = PrivateTmp::create("tr").map_err(|_| "truth probe failed")?;
            let code = curl_status(pr, &pr.truth_url, tmp.path(), true);
            ensure!(
                code.map_err(|_| "truth probe failed")? == "200",
                "truth probe != 200"
            );
        }
        if pr.fc_on() && !skip_legacy_fc {
            let tag = link_release_tag(&env.rsi_dir.join("current")).unwrap_or_else(|| fb.into());
            let head =
                landings_head(&env.rsi_dir, &tag).ok_or_else(|| format!("fc: no .head {tag}"))?;
            probe_fc(pr, &head)?;
        }
    }
    if let Some(cmd) = &env.probe.health_cmd {
        ensure!(
            run_sh(cmd)?.status.success(),
            "SPAWN_UPGRADE_HEALTH_CMD failed"
        );
    }
    Ok(())
}

pub(crate) fn perform_rollback(
    env: &OpsEnv,
    actor: &str,
    uid: &str,
    tags: (&str, &str),
    role: UpgradeRole,
    reason: &str,
    unit_sets: (&[String], &[String]),
) -> Result<(), String> {
    let (units, force_restore) = unit_sets;
    let (from, prev) = tags;
    let (sep, rsi) = (now_epoch(), &env.rsi_dir);
    let rec = |status: &str, cur: &str, msg: &str| {
        let mut st = UpgradeState::make(uid, status, role, (cur, prev), sep, units);
        st.rolled_back_from = from.into();
        st.reason = sanitize(msg);
        record_event(rsi, &st, actor, (from, prev), msg)
    };
    let pdir = rsi.join("releases").join(prev);
    let restore = (|| -> Result<(), String> {
        let ok = !prev.is_empty() && valid_tag(prev) && is_dir(&pdir);
        ensure!(ok, "no prev '{prev}'");
        warn!(actor, "rolling back ({actor}): {from} -> {prev} ({reason})");
        let tar = pdir.join("web.tar.gz");
        if is_reg(&tar) && !is_dir(&rsi.join("web-extracted").join(prev)) {
            validate_tarball(&tar).and_then(|()| prepare_web(rsi, prev))?;
        }
        activate_release_links(rsi, prev, false)?;
        let _ = atomic_symlink(&format!("releases/{prev}"), &rsi.join("previous"));
        Ok(())
    })();
    if let Err(msg) = restore {
        let _ = rec("rollback_failed", from, &msg);
        return Err(msg);
    }
    let mut rbu = units.to_vec();
    rbu.retain(|u| force_restore.iter().any(|f| f == u) || !unit_clean_stop(env, u));
    let pr = &env.probe;
    let skip_legacy_fc = prev.starts_with("pre-upgrade-") && landings_head(rsi, prev).is_none();
    if skip_legacy_fc && pr.fc_on() {
        warn!(
            actor,
            "skipping feature-contract probe for legacy snapshot {prev}: missing feature-landings.json"
        );
    }
    let recovered = sync_cp_dropins(env, prev, role, rbu.len())
        .and_then(|()| rb_restart(env, actor, prev, &rbu))
        .and_then(|()| {
            probe_health_opt(
                env,
                role,
                &rbu,
                (pr.retries, pr.interval_secs),
                prev,
                skip_legacy_fc,
            )
        });
    if let Err(e) = recovered {
        let full = format!("{reason}; rollback recovery failed: {e}");
        warn!(actor, "{full}");
        let _ = rec("rollback_failed", prev, &full);
        return Err(full);
    }
    rec("rolled_back", prev, reason)?;
    say!(actor, "rolled back cleanly to {prev}");
    if role.has_cp() {
        record_deploy(rsi, prev, role, &format!("rollback {from} -> {prev}"));
    }
    Ok(())
}
pub(crate) fn record_deploy(rsi: &Path, tag: &str, role: UpgradeRole, reason: &str) {
    if !role.has_cp() || !valid_tag(tag) {
        return;
    }
    let Some(head) = landings_head(rsi, tag) else {
        warn!(
            "self-upgrade",
            "deploy record: missing feature-landings.json for {tag}"
        );
        return;
    };
    if config::env_value("SPAWN_DATABASE_URL").is_none() {
        warn!(
            "self-upgrade",
            "deploy record: SPAWN_DATABASE_URL unset for {tag}"
        );
        return;
    }
    let bin = rsi.join("releases").join(tag).join("spawn");
    if !is_exec(&bin) {
        return;
    }
    let mut cmd = Command::new(&bin);
    cmd.args(["mission", "deployed", "--head", &head, "--ok", "true"]);
    match cmd.args(["--by", "owner", "--reason", reason]).output() {
        Ok(o) if o.status.success() => {
            say!("self-upgrade", "recorded deploy head={}…", &head[..12]);
        }
        Ok(o) => warn!(
            "self-upgrade",
            "deploy record failed: {}",
            sanitize(&String::from_utf8_lossy(&o.stderr))
        ),
        Err(e) => warn!("self-upgrade", "deploy record error: {e}"),
    }
}

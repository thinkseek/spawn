//! `spawn ops credential-health`: native Keep credential health & migration audit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::config::{env_value, open_store};

use super::{cmd_out, env_path, expand_home, home, ls, nm};

pub(super) const DEFAULT_MANIFEST: &str =
    include_str!("../../../../scripts/keep/credentials.manifest");
const KIND: &str = "credential_health";
const HOST: &str = "spawn-units";
const CRED_CLS: &str = "delivery_missing not_loaded service_down legacy_env";
const UPSTREAM_CLS: &str = "upstream_down";
const GO_UNITS: &str = "spawn-node-edge.service spawn-node-gw.service spawn-node-out.service";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ManifestRow {
    pub(super) id: String,
    pub(super) units: Vec<String>,
    pub(super) health_url: String,
    pub(super) legacy_file: String,
}

fn uctl(args: &[&str]) -> String {
    cmd_out("systemctl", &[&["--user"], args].concat())
}

fn ok_url(u: &str) -> bool {
    if u == "-" || u.starts_with("http://") || u.starts_with("https://") {
        return true;
    }
    let ux = u.strip_prefix("unix://").and_then(|r| r.split_once('|'));
    ux.is_some_and(|(s, p)| {
        (s.starts_with('/') || s.starts_with("~/") || s.starts_with("%t/")) && p.starts_with('/')
    })
}

pub(super) fn parse_manifest(text: &str) -> Result<Vec<ManifestRow>, String> {
    let (mut rows, mut seen) = (Vec::new(), BTreeSet::new());
    let ok_c = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    for raw in text.lines() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if raw.contains('#') {
            return Err("inline '#'".into());
        }
        let mut f: Vec<String> = raw.split('|').map(|s| s.trim().into()).collect();
        if f.len() == 8 && f[2].starts_with("unix://") && f[3].starts_with('/') {
            f[2] = format!("{}|{}", f[2], f[3]);
            f.remove(3);
        }
        let id = f.first().map_or("", String::as_str);
        let id_ok = id.starts_with(|c: char| c.is_ascii_alphanumeric()) && id.chars().all(ok_c);
        let bad = f.len() != 7 || f.iter().any(String::is_empty) || !id_ok || id == HOST;
        let bad = bad || !seen.insert(f[0].clone()) || !ok_url(&f[2]);
        if bad || f[4].ends_with('/') || f[6].ends_with('/') {
            return Err(format!("invalid row: {t}"));
        }
        let units = if f[1] == "-" {
            vec![]
        } else {
            f[1].split(',').map(str::to_string).collect()
        };
        let (id, health_url, legacy_file) = (f[0].clone(), f[2].clone(), f[4].clone());
        rows.push(ManifestRow {
            id,
            units,
            health_url,
            legacy_file,
        });
    }
    if rows.is_empty() {
        Err("empty manifest".into())
    } else {
        Ok(rows)
    }
}

pub(super) fn sha256_file_hex(path: &Path) -> Option<String> {
    let m = fs::symlink_metadata(path).ok()?;
    let bytes = (!m.file_type().is_symlink() && m.is_file()).then(|| fs::read(path).ok())??;
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(hex, "{b:02x}");
    }
    Some(hex)
}

pub(super) fn sha256_prefix16(hex: &str) -> &str {
    &hex[..hex.len().min(16)]
}

pub(super) fn unit_has_legacy_env_file(text: &str, leg_exp: &Path, leg_raw: &str) -> bool {
    let (leg_s, base, hm, raw_exp) = (
        leg_exp.to_string_lossy(),
        nm(leg_exp),
        home(),
        expand_home(leg_raw),
    );
    for l in text.lines().map(str::trim) {
        let Some(r) = l.strip_prefix("EnvironmentFile") else {
            continue;
        };
        let Some(r) = r.trim_start().strip_prefix('=') else {
            continue;
        };
        let v = r.trim().trim_matches('"').trim();
        let v = v.strip_prefix('-').unwrap_or(v);
        let rhs = match v.strip_prefix("%h/").or_else(|| v.strip_prefix("~/")) {
            Some(x) => hm.join(x).to_string_lossy().into_owned(),
            None => v.into(),
        };
        let p = Path::new(&rhs);
        if rhs == leg_s || rhs == leg_raw || p == raw_exp || (!base.is_empty() && nm(p) == base) {
            return true;
        }
    }
    false
}

fn runtime_dir() -> PathBuf {
    let uid = rustix::process::geteuid().as_raw();
    env_path("XDG_RUNTIME_DIR", PathBuf::from(format!("/run/user/{uid}")))
}

fn probe_health(url: &str) -> String {
    let base = ["-s", "-m", "5", "-o", "/dev/null", "-w", "%{http_code}"];
    let mut args: Vec<String> = base.into_iter().map(String::from).collect();
    let tgt = if let Some((rs, hp)) = url.strip_prefix("unix://").and_then(|r| r.split_once('|')) {
        let sock = match rs.strip_prefix("%t/") {
            Some(r) => runtime_dir().join(r),
            None => expand_home(rs),
        };
        let ok = fs::symlink_metadata(&sock)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_socket());
        if !ok {
            return "000".into();
        }
        args.extend(["--unix-socket".into(), sock.to_string_lossy().into_owned()]);
        format!("http://localhost{hp}")
    } else {
        url.into()
    };
    args.extend(["--".into(), tgt]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let c = cmd_out("curl", &refs);
    if c.len() == 3 && c.bytes().all(|b| b.is_ascii_digit()) {
        c
    } else {
        "000".into()
    }
}

fn is_0600(p: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(p) else {
        return false;
    };
    !m.file_type().is_symlink()
        && m.is_file()
        && m.len() > 0
        && m.permissions().mode() & 0o777 == 0o600
}

fn mtime_stale(ru: &str, file: &Path) -> bool {
    let pid: u32 = uctl(&["show", ru, "-p", "MainPID", "--value"])
        .parse()
        .unwrap_or(0);
    let mt = |p: &Path| fs::symlink_metadata(p).ok()?.modified().ok();
    let st = (pid > 0)
        .then(|| mt(Path::new(&format!("/proc/{pid}"))))
        .flatten();
    st.zip(mt(file))
        .is_some_and(|(s, d)| d.duration_since(s).is_ok_and(|x| x.as_secs() > 60))
}

pub(super) fn run(args: &[String]) -> Result<i32, String> {
    let s: Vec<&str> = args.iter().map(String::as_str).collect();
    match s.as_slice() {
        [] => run_check(env_value("CH_MANIFEST").as_deref().map(Path::new)),
        ["--manifest", p] => run_check(Some(Path::new(p))),
        ["--validate-manifest", p] => {
            let txt = fs::read_to_string(p).map_err(|e| e.to_string())?;
            Ok(parse_manifest(&txt).map_or(2, |_| 0))
        }
        ["--audit-keep-migration"] => Ok(run_audit(false)),
        ["--audit-keep-migration", "--json"] | ["--json", "--audit-keep-migration"] => {
            Ok(run_audit(true))
        }
        _ => Ok(2),
    }
}

fn check_row(
    row: &ManifestRow,
    dirs: (&Path, &Path, &Path),
    units: &BTreeMap<String, String>,
    faults: &mut BTreeMap<(String, String), String>,
) {
    let (file, udir, cred) = (dirs.0.join(&row.id), dirs.1, dirs.2);
    let mut add = |c: &str, m: String| faults.insert((row.id.clone(), c.into()), m);
    let grace: u64 = env_value("CH_BOOT_GRACE_S")
        .and_then(|s| s.parse().ok())
        .unwrap_or(900);
    let p_up = fs::read_to_string("/proc/uptime").ok();
    let p_up = p_up
        .as_deref()
        .and_then(|s| s.split('.').next()?.parse().ok());
    let up = env_value("CH_UPTIME_S")
        .and_then(|s| s.parse().ok())
        .or(p_up)
        .unwrap_or(u64::MAX);
    let ok_f = is_0600(&file);
    let in_grace = !ok_f && up <= grace;
    if !ok_f && !in_grace {
        add(
            "delivery_missing",
            format!("{} missing/not 0600", file.display()),
        );
    }
    let mut down = Vec::new();
    for ru in &row.units {
        let act = uctl(&["is-active", ru]);
        if act != "active" {
            down.push(format!("{ru}:{act}"));
            continue;
        }
        let d_h = sha256_file_hex(&file);
        let l_h = sha256_file_hex(&cred.join(ru).join(&row.id));
        match (d_h, l_h) {
            (Some(dh), Some(lh)) if dh != lh => {
                let (dp, lp) = (sha256_prefix16(&dh), sha256_prefix16(&lh));
                add("not_loaded", format!("digest {dp} != {lp}"));
            }
            (Some(_), None) if mtime_stale(ru, &file) => {
                add("not_loaded", format!("mtime newer than {ru}"));
            }
            _ => {}
        }
    }
    let code = if row.units.is_empty() || row.health_url == "-" {
        "200".into()
    } else {
        probe_health(&row.health_url)
    };
    if (!down.is_empty() || code != "200") && !in_grace {
        if code != "200" {
            down.push(format!("probe {code}"));
        }
        add("service_down", down.join("; "));
    }
    let mut leg = Vec::new();
    if row.legacy_file != "-" {
        let lp = expand_home(&row.legacy_file);
        let hit = |t: &str| unit_has_legacy_env_file(t, &lp, &row.legacy_file);
        if lp.exists() {
            leg.push("legacy file");
        }
        let d_hit = ls(udir)
            .iter()
            .any(|p| fs::read_to_string(p).is_ok_and(|t| hit(&t)));
        if units.values().any(|t| hit(t)) || d_hit {
            leg.push("legacy env");
        }
    }
    let lc = format!("LoadCredential={}:", row.id);
    for ru in &row.units {
        let Some(t) = units.get(ru).filter(|t| !t.is_empty()) else {
            continue;
        };
        if t.lines()
            .any(|l| l.trim_start().starts_with("EnvironmentFile"))
        {
            leg.push("EnvironmentFile");
        }
        if !t.lines().any(|l| l.trim_start().starts_with(&lc)) {
            leg.push("no LoadCredential");
        }
    }
    if !leg.is_empty() {
        add("legacy_env", leg.join("; "));
    }
}

pub(super) fn parse_upstream_probes(raw: &str) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let ok_c = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    for item in raw.split([',', '\n']) {
        let Some((name, rhs)) = item.trim().split_once('=') else {
            continue;
        };
        let (url, cred) = match rhs.split_once('|') {
            Some((u, c)) if !u.trim().starts_with("unix://") => {
                let cid = c.trim();
                if cid.is_empty() || cid.contains("..") || !cid.chars().all(ok_c) {
                    continue;
                }
                (u.trim(), Some(cid.to_string()))
            }
            _ => (rhs.trim(), None),
        };
        let name = name.trim();
        if name.is_empty()
            || !name.chars().all(ok_c)
            || !ok_url(url)
            || url == "-"
            || !seen.insert(name.to_string())
        {
            continue;
        }
        out.push((name.to_string(), url.to_string(), cred));
    }
    out
}

fn probe_health_with_bearer(url: &str, token: Option<&str>) -> String {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let Some(tok) = token
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.contains(['\r', '\n', '"']))
    else {
        return probe_health(url);
    };
    let Ok(mut child) = Command::new("curl")
        .args([
            "-s",
            "-m",
            "5",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-K",
            "-",
            "--",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return "000".into();
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(format!("header = \"Authorization: Bearer {tok}\"\n").as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return "000".into();
    };
    let c = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if c.len() == 3 && c.bytes().all(|b| b.is_ascii_digit()) {
        c
    } else {
        "000".into()
    }
}

fn check_upstream_probes(
    probes: &[(String, String, Option<String>)],
    keep_dir: &Path,
    faults: &mut BTreeMap<(String, String), String>,
) {
    for (name, url, cred_id) in probes {
        let token = match cred_id {
            Some(cid) => {
                let p = keep_dir.join(cid);
                let Ok(tok) = fs::read_to_string(&p) else {
                    faults.insert(
                        (name.clone(), UPSTREAM_CLS.into()),
                        format!("cred {cid} unreadable"),
                    );
                    continue;
                };
                Some(tok)
            }
            None => None,
        };
        let code = probe_health_with_bearer(url, token.as_deref());
        if code != "200" {
            faults.insert((name.clone(), UPSTREAM_CLS.into()), format!("probe {code}"));
        }
    }
}

fn sync_alerts(
    rows: &[ManifestRow],
    probes: &[(String, String, Option<String>)],
    faults: &BTreeMap<(String, String), String>,
) {
    let Ok(store) = open_store() else { return };
    let open = store.open_alert_rows_of(&[KIND]).unwrap_or_default();
    let now = spawn_core::server_error::now_ms() / 1_000;
    let mut subjs: Vec<_> = rows.iter().map(|r| (r.id.clone(), CRED_CLS)).collect();
    for (name, _, _) in probes {
        subjs.push((name.clone(), UPSTREAM_CLS));
    }
    subjs.push((HOST.into(), "go_unit_pg_isolation"));
    for (subj, clist) in subjs {
        for cls in clist.split_whitespace() {
            let pre = format!("{KIND}:{subj}:{cls}:");
            let keys = open.iter().filter_map(|v| v["key"].as_str());
            let mine: Vec<_> = keys.filter(|k| k.starts_with(&pre)).collect();
            if let Some(why) = faults.get(&(subj.clone(), cls.into())) {
                if mine.is_empty() {
                    let rec = json!({"type": "alert.fired", "key": format!("{pre}{now}"), "kind": KIND, "subject": subj, "evidence": {"class": cls}, "text": format!("{subj}: {why}"), "notice": false});
                    let _ = store.alert_record(&rec);
                }
            } else {
                for key in mine {
                    let rec = json!({"type": "alert.cleared", "key": key, "kind": KIND, "subject": subj, "evidence": {"class": cls}});
                    let _ = store.alert_record(&rec);
                }
            }
        }
    }
}

fn run_check(manifest_path: Option<&Path>) -> Result<i32, String> {
    let txt = match manifest_path {
        Some(p) => fs::read_to_string(p).map_err(|e| e.to_string())?,
        None => DEFAULT_MANIFEST.into(),
    };
    let Ok(rows) = parse_manifest(&txt) else {
        return Ok(2);
    };
    let keep = env_path("CH_KEEP_DIR", PathBuf::from("/run/keep"));
    let udir = env_path("CH_UNIT_DIR", home().join(".config/systemd/user"));
    let cred = env_path("CH_CREDENTIALS_ROOT", runtime_dir().join("credentials"));
    let mut units = BTreeMap::new();
    for l in uctl(&["list-unit-files", "--no-legend", "spawn-*"]).lines() {
        if let Some(u) = l
            .split_whitespace()
            .next()
            .filter(|u| u.starts_with("spawn-"))
        {
            units.insert(u.into(), uctl(&["cat", u]));
        }
    }
    let mut faults = BTreeMap::new();
    for r in &rows {
        check_row(r, (&keep, &udir, &cred), &units, &mut faults);
    }
    let upstream_raw = env_value("CH_UPSTREAM_PROBES")
        .or_else(|| env_value("SPAWN_CREDENTIAL_UPSTREAM_PROBES"))
        .unwrap_or_default();
    let probes = parse_upstream_probes(&upstream_raw);
    check_upstream_probes(&probes, &keep, &mut faults);
    let pg = |t: &str| t.contains("spawn.env") || t.contains("DATABASE_URL");
    for gu in GO_UNITS.split_whitespace() {
        let f_pg = fs::read_to_string(udir.join(gu)).is_ok_and(|t| pg(&t));
        if units.get(gu).is_some_and(|t| pg(t)) || f_pg {
            faults.insert(
                (HOST.into(), "go_unit_pg_isolation".into()),
                format!("PG leak: {gu}"),
            );
        }
    }
    for ((s, c), w) in &faults {
        println!("credential-health: FAULT {c}: {s}: {w}");
    }
    if faults.is_empty() {
        println!(
            "credential-health: ok ({} row(s), {} upstream probe(s))",
            rows.len(),
            probes.len()
        );
    }
    sync_alerts(&rows, &probes, &faults);
    Ok(0)
}

fn run_audit(json_out: bool) -> i32 {
    let repo = PathBuf::from("deploy/systemd");
    let def = if repo.is_dir() {
        repo
    } else {
        home().join(".config/systemd/user")
    };
    let env_d = env_value("CH_DEPLOY_SYSTEMD_DIR").or_else(|| env_value("CH_UNIT_DIR"));
    let dir = env_d.map_or(def, PathBuf::from);
    if !dir.is_dir() {
        return 2;
    }
    let (mut keep_n, mut none_n, mut pend_n) = (0_u64, 0_u64, 0_u64);
    let (mut go_bad, mut proxy_bad, mut path_bad) = (Vec::new(), Vec::new(), Vec::new());
    for p in ls(&dir) {
        let (name, ext) = (nm(&p), p.extension().and_then(|x| x.to_str()).unwrap_or(""));
        let Ok(mut full) = fs::read_to_string(&p) else {
            continue;
        };
        if name.starts_with("spawn-") && ext.eq_ignore_ascii_case("service") {
            for d in ls(&dir.join(format!("{name}.d"))) {
                if let Ok(t) = fs::read_to_string(&d) {
                    full = format!("{full}\n{t}");
                }
            }
            let act = |l: &&str| !l.is_empty() && !l.starts_with('#') && !l.starts_with(';');
            let ls_: Vec<_> = full.lines().map(str::trim).filter(act).collect();
            let lc = ls_.iter().any(|l| l.starts_with("LoadCredential="));
            let opt = |l: &str| {
                (name == "spawn-node-out.service" && l.contains("node-out.env"))
                    || (name == "spawn-node-gw.service" && l.contains("node-gw.env"))
            };
            let ef = ls_
                .iter()
                .any(|l| l.starts_with("EnvironmentFile=") && !opt(l));
            let is_go = GO_UNITS.split_whitespace().any(|g| g == name);
            if is_go && (full.contains("spawn.env") || full.contains("DATABASE_URL")) {
                go_bad.push(name.to_string());
            }
            if ls_
                .iter()
                .any(|l| l.starts_with("Environment=") && l.contains("127.0.0.1:10801"))
            {
                proxy_bad.push(name.to_string());
            }
            match (lc, ef) {
                (true, false) => keep_n += 1,
                (false, false) => none_n += 1,
                _ => pend_n += 1,
            }
        } else if name.starts_with("spawn-")
            && ext.eq_ignore_ascii_case("path")
            && full
                .lines()
                .map(str::trim)
                .any(|l| l.starts_with("PathExists="))
        {
            path_bad.push(name.to_string());
        }
    }
    let ok = go_bad.is_empty() && proxy_bad.is_empty() && path_bad.is_empty();
    let tot = keep_n + none_n + pend_n;
    let disp = dir.display();
    if json_out {
        let out = json!({"audit_dir": disp.to_string(), "total": tot, "keep_managed": keep_n, "no_secrets": none_n, "pending_migration": pend_n, "ok": ok, "go_violations": go_bad, "proxy_violations": proxy_bad, "path_violations": path_bad});
        println!("{out}");
    } else {
        println!(
            "credential-health: audit ({disp}): total={tot} keep={keep_n} none={none_n} pending={pend_n} ok={ok}"
        );
    }
    i32::from(!ok)
}

//! Shared state, locking, redaction, fs/verify helpers, audit logging, and release pruning.

use std::collections::BTreeSet;
use std::fmt::{Display, Write as _};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::{FlockOperation as Flop, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn err<E: Display>(ctx: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}
pub(crate) fn env_s(key: &str, def: &str) -> String {
    config::env_value(key).unwrap_or_else(|| def.into())
}
pub(crate) fn env_u(key: &str, def: u64) -> u64 {
    config::env_value(key)
        .and_then(|v| v.parse().ok())
        .unwrap_or(def)
}
pub(crate) fn env_1(key: &str) -> bool {
    config::env_value(key).as_deref() == Some("1")
}
pub(crate) fn split_cmd(raw: &str) -> Vec<String> {
    raw.split_whitespace().map(str::to_string).collect()
}
pub(crate) fn mkdir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(err("mkdir"))
}
pub(crate) fn lstat(path: &Path) -> Result<Metadata, String> {
    fs::symlink_metadata(path).map_err(err("stat"))
}
pub(crate) fn chmod(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(err("chmod"))
}
pub(crate) fn is_reg(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}
pub(crate) fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}
pub(crate) fn is_sym(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}
pub(crate) fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}
pub(crate) fn is_exec(path: &Path) -> bool {
    let ok = |m: Metadata| m.file_type().is_file() && (m.permissions().mode() & 0o111) != 0;
    fs::symlink_metadata(path).is_ok_and(ok)
}
pub(crate) fn valid_tag(tag: &str) -> bool {
    crate::nodes::valid_tag(tag)
}
pub(crate) fn is_hex40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
#[rustfmt::skip]
pub(crate) fn tmp_id() -> String {
    let mut raw = [0u8; 8];
    let _ = SystemRandom::new().fill(&mut raw);
    let hex = spawn_core::node_proto::codec::hex(&raw);
    format!("{}.{}.{hex}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed))
}
pub(crate) fn create_private_file(path: &Path) -> Result<(), String> {
    let flags = OFlags::NOFOLLOW.bits().cast_signed();
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(path)
        .map_err(err("open private file"))?;
    drop(file);
    chmod(path, 0o600)
}
pub(crate) struct PrivateTmp {
    dir: PathBuf,
    file: PathBuf,
}
impl PrivateTmp {
    pub(crate) fn create(tag: &str) -> Result<Self, String> {
        ensure!(
            !tag.is_empty()
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid private temp tag"
        );
        let base = std::env::temp_dir();
        for _ in 0..8 {
            let mut raw = [0u8; 12];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| "random suffix".to_string())?;
            let mut hex = String::with_capacity(raw.len() * 2);
            for b in raw {
                let _ = write!(hex, "{b:02x}");
            }
            let dir = base.join(format!(".spawn-{tag}-{hex}"));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&dir).map_err(err("stat tmp dir"))?;
                    if !meta.file_type().is_dir() || (meta.permissions().mode() & 0o077) != 0 {
                        let _ = fs::remove_dir(&dir);
                        return Err(format!("insecure temp dir {}", dir.display()));
                    }
                    let file = dir.join("body");
                    if let Err(e) = create_private_file(&file) {
                        let _ = fs::remove_file(&file);
                        let _ = fs::remove_dir(&dir);
                        return Err(e);
                    }
                    return Ok(Self { dir, file });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("create temp dir: {e}")),
            }
        }
        Err("could not create private temp dir".into())
    }
    pub(crate) fn path(&self) -> &Path {
        &self.file
    }
}
impl Drop for PrivateTmp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
        let _ = fs::remove_dir(&self.dir);
    }
}
pub(crate) fn sanitize(raw: &str) -> String {
    redact_line(raw).chars().take(300).collect()
}
pub(crate) fn run_cmd(cmd: &[String], args: &[&str]) -> Result<Output, String> {
    let (prog, base) = cmd.split_first().ok_or("empty command")?;
    Command::new(prog)
        .args(base)
        .args(args)
        .output()
        .map_err(err(prog))
}
pub(crate) fn run_sh(script: &str) -> Result<Output, String> {
    Command::new("bash")
        .args(["-c", script])
        .output()
        .map_err(err("bash"))
}
pub(crate) fn tar_extract(tar: &Path, dst: &Path) -> Result<bool, String> {
    let mut cmd = Command::new("tar");
    cmd.args(["--no-same-owner", "--no-same-permissions", "-xzf"])
        .arg(tar)
        .arg("-C")
        .arg(dst);
    Ok(cmd.status().map_err(err("tar"))?.success())
}
pub(crate) fn dir_entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    for ent in fs::read_dir(dir).map_err(err("read_dir"))? {
        let ent = ent.map_err(err("read_dir"))?;
        out.push((ent.file_name().to_string_lossy().into_owned(), ent.path()));
    }
    Ok(out)
}
pub(crate) fn atomic_write(dest: &Path, body: &str) -> Result<(), String> {
    let par = dest.parent().ok_or("no parent")?;
    let base = dest
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("bad name")?;
    mkdir(par)?;
    let tmp = par.join(format!(".{base}.tmp.{}", tmp_id()));
    let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed();
    let result = (|| -> Result<(), String> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(flags)
            .open(&tmp)
            .map_err(err("open"))?;
        f.write_all(body.as_bytes()).map_err(err("write"))?;
        f.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(err("chmod"))?;
        f.sync_all().map_err(err("sync"))?;
        fs::rename(&tmp, dest).map_err(err("rename"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpgradeRole {
    ControlPlane,
    WorkerNode,
    Unified,
}
impl UpgradeRole {
    pub(crate) fn parse(txt: &str) -> Result<Self, String> {
        match txt {
            "control-plane" => Ok(Self::ControlPlane),
            "worker-node" => Ok(Self::WorkerNode),
            "unified" => Ok(Self::Unified),
            _ => Err("--role must be 'control-plane', 'worker-node', or 'unified'".into()),
        }
    }
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ControlPlane => "control-plane",
            Self::WorkerNode => "worker-node",
            Self::Unified => "unified",
        }
    }
    pub(crate) const fn has_cp(self) -> bool {
        matches!(self, Self::ControlPlane | Self::Unified)
    }
    pub(crate) const fn has_wk(self) -> bool {
        matches!(self, Self::WorkerNode | Self::Unified)
    }
    pub(crate) fn default_units(self) -> String {
        let cp = env_s(
            "SPAWN_UPGRADE_CONTROL_UNITS",
            "spawn-node-gateway.service,spawn-serve.service",
        );
        let wk = env_s(
            "SPAWN_UPGRADE_WORKER_UNITS",
            "spawn-loop.service,spawn-integrate.service,spawn-node.service",
        );
        match self {
            Self::ControlPlane => cp,
            Self::WorkerNode => wk,
            Self::Unified => env_s("SPAWN_UPGRADE_UNIFIED_UNITS", &format!("{cp},{wk}")),
        }
    }
}

const fn schema_v1() -> u32 {
    1
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct UpgradeState {
    #[serde(default = "schema_v1")]
    pub(crate) schema_version: u32,
    pub(crate) update_id: String,
    pub(crate) status: String,
    pub(crate) role: String,
    pub(crate) current_version: String,
    pub(crate) previous_version: String,
    pub(crate) started_at: String,
    pub(crate) started_at_epoch: u64,
    pub(crate) updated_at: String,
    pub(crate) updated_at_epoch: u64,
    pub(crate) watch_window_until: u64,
    pub(crate) consecutive_failures: u32,
    pub(crate) rolled_back_from: String,
    pub(crate) units: Vec<String>,
    pub(crate) reason: String,
}
impl UpgradeState {
    pub(crate) fn make(
        uid: &str,
        status: &str,
        role: UpgradeRole,
        vers: (&str, &str),
        sep: u64,
        units: &[String],
    ) -> Self {
        let ep = now_epoch();
        Self {
            schema_version: 1,
            update_id: uid.into(),
            status: status.into(),
            role: role.as_str().into(),
            current_version: vers.0.into(),
            previous_version: vers.1.into(),
            started_at: fmt_utc(sep, false),
            started_at_epoch: sep,
            updated_at: fmt_utc(ep, false),
            updated_at_epoch: ep,
            units: units.to_vec(),
            ..Self::default()
        }
    }
    pub(crate) fn touch(
        &self,
        status: &str,
        role: UpgradeRole,
        fails: u32,
        units: &[String],
        reason: &str,
    ) -> Self {
        let ep = now_epoch();
        Self {
            status: status.into(),
            role: role.as_str().into(),
            updated_at: fmt_utc(ep, false),
            updated_at_epoch: ep,
            consecutive_failures: fails,
            rolled_back_from: String::new(),
            units: units.to_vec(),
            reason: sanitize(reason),
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProbeCfg {
    pub(crate) serve_url: String,
    pub(crate) serve_expect_codes: String,
    pub(crate) gateway_url: String,
    pub(crate) gateway_expect_codes: String,
    pub(crate) truth_url: String,
    pub(crate) serve_token_file: Option<PathBuf>,
    pub(crate) verify_feature_contract: bool,
    pub(crate) timeout_secs: u64,
    pub(crate) retries: u32,
    pub(crate) interval_secs: u64,
    pub(crate) curl_cmd: Vec<String>,
    pub(crate) health_cmd: Option<String>,
}
impl ProbeCfg {
    pub(crate) fn from_env() -> Self {
        let gwc = "200,400,401,403,404,405";
        Self {
            serve_url: env_s("SPAWN_UPGRADE_SERVE_URL", "http://127.0.0.1:8787/"),
            serve_expect_codes: env_s("SPAWN_UPGRADE_SERVE_EXPECT_CODES", "200"),
            gateway_url: env_s("SPAWN_UPGRADE_GATEWAY_URL", "http://127.0.0.1:18096/"),
            gateway_expect_codes: env_s("SPAWN_UPGRADE_GATEWAY_EXPECT_CODES", gwc),
            truth_url: String::new(),
            serve_token_file: config::env_value("SPAWN_SERVE_TOKEN_FILE").map(PathBuf::from),
            verify_feature_contract: env_1("SPAWN_UPGRADE_VERIFY_FEATURE_CONTRACT"),
            timeout_secs: env_u("SPAWN_UPGRADE_PROBE_TIMEOUT", 5),
            retries: u32::try_from(env_u("SPAWN_UPGRADE_PROBE_RETRIES", 5)).unwrap_or(5),
            interval_secs: env_u("SPAWN_UPGRADE_PROBE_INTERVAL", 1),
            curl_cmd: split_cmd(&env_s("SPAWN_UPGRADE_CURL", "curl")),
            health_cmd: config::env_value("SPAWN_UPGRADE_HEALTH_CMD"),
        }
    }
    pub(crate) fn fc_on(&self) -> bool {
        let tok = config::env_value("SPAWN_SERVE_TOKEN").is_some();
        self.verify_feature_contract || self.serve_token_file.is_some() || tok
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OpsEnv {
    pub(crate) rsi_dir: PathBuf,
    pub(crate) unit_dir: PathBuf,
    pub(crate) systemctl: Vec<String>,
    pub(crate) probe: ProbeCfg,
}
impl OpsEnv {
    pub(crate) fn from_env() -> Self {
        let home = config::home_dir().unwrap_or_else(|| ".".into());
        let xdg =
            config::env_value("XDG_CONFIG_HOME").map(|x| PathBuf::from(x).join("systemd/user"));
        let unit_dir = config::env_value("SPAWN_UNIT_DIR")
            .map(PathBuf::from)
            .or(xdg)
            .unwrap_or_else(|| home.join(".config/systemd/user"));
        Self {
            rsi_dir: default_rsi_dir(),
            unit_dir,
            systemctl: split_cmd(&env_s("SPAWN_UPGRADE_SYSTEMCTL", "systemctl --user")),
            probe: ProbeCfg::from_env(),
        }
    }
}

pub(crate) struct FileLock(File);
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, Flop::Unlock);
    }
}
impl FileLock {
    pub(crate) fn acquire(path: &Path, blocking: bool) -> Result<Option<Self>, String> {
        if let Some(par) = path.parent() {
            mkdir(par)?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        opts.custom_flags(OFlags::NOFOLLOW.bits().cast_signed());
        let file = opts.open(path).map_err(err("lock"))?;
        let op = if blocking {
            Flop::LockExclusive
        } else {
            Flop::NonBlockingLockExclusive
        };
        match rustix::fs::flock(&file, op) {
            Ok(()) => Ok(Some(Self(file))),
            Err(rustix::io::Errno::WOULDBLOCK) if !blocking => Ok(None),
            Err(e) => Err(format!("flock {}: {e}", path.display())),
        }
    }
}

pub(crate) fn default_rsi_dir() -> PathBuf {
    let dir = config::env_value("SPAWN_RSI_DIR").or_else(|| config::env_value("SPAWN_LIVE"));
    let home = || config::home_dir().unwrap_or_else(|| ".".into());
    dir.map_or_else(|| home().join(".local/share/spawn-rsi"), PathBuf::from)
}
pub(crate) fn next_val<'a>(args: &'a [String], i: &mut usize, fl: &str) -> Result<&'a str, String> {
    *i += 1;
    let v = args
        .get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{fl} needs value"))?;
    ensure!(!v.is_empty(), "{fl} needs non-empty value");
    Ok(v)
}
pub(crate) fn parse_u64(fl: &str, val: &str, min: u64) -> Result<u64, String> {
    let num: u64 = val.parse().map_err(|_| format!("{fl} bad int '{val}'"))?;
    ensure!(num >= min, "{fl} must be >= {min}");
    Ok(num)
}
pub(crate) fn apply_common_flag(
    env: &mut OpsEnv,
    args: &[String],
    idx: &mut usize,
) -> Result<bool, String> {
    let (fl, pr) = (args[*idx].as_str(), &mut env.probe);
    match fl {
        "--rsi-dir" => env.rsi_dir = next_val(args, idx, fl)?.into(),
        "--serve-url" => pr.serve_url = next_val(args, idx, fl)?.into(),
        "--serve-expect-codes" => pr.serve_expect_codes = next_val(args, idx, fl)?.into(),
        "--gateway-url" => pr.gateway_url = next_val(args, idx, fl)?.into(),
        "--gateway-expect-codes" => pr.gateway_expect_codes = next_val(args, idx, fl)?.into(),
        "--serve-token-file" => pr.serve_token_file = Some(next_val(args, idx, fl)?.into()),
        "--probe-timeout" => pr.timeout_secs = parse_u64(fl, next_val(args, idx, fl)?, 1)?,
        "--probe-retries" => {
            let n = parse_u64(fl, next_val(args, idx, fl)?, 1)?;
            pr.retries = u32::try_from(n).unwrap_or(u32::MAX);
        }
        "--probe-interval" => pr.interval_secs = parse_u64(fl, next_val(args, idx, fl)?, 0)?,
        "--systemctl" => env.systemctl = split_cmd(next_val(args, idx, fl)?),
        "--curl" => pr.curl_cmd = split_cmd(next_val(args, idx, fl)?),
        _ => return Ok(false),
    }
    Ok(true)
}
pub(crate) fn now_epoch() -> u64 {
    let sys = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    };
    config::env_value("SPAWN_UPGRADE_NOW_EPOCH")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(sys)
}
pub(crate) fn fmt_utc(ep: u64, compact: bool) -> String {
    let z = (ep / 86_400).cast_signed() + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let mon = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = yoe.cast_signed() + era * 400 + i64::from(mon <= 2);
    let (hh, mm, ss) = ((ep % 86_400) / 3600, (ep % 3600) / 60, ep % 60);
    if compact {
        format!("{yr:04}{mon:02}{day:02}T{hh:02}{mm:02}{ss:02}Z")
    } else {
        format!("{yr:04}-{mon:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}Z")
    }
}
pub(crate) fn new_update_id() -> String {
    let mut b = [0u8; 4];
    let _ = SystemRandom::new().fill(&mut b);
    let ts = fmt_utc(now_epoch(), true);
    format!("upd-{ts}-{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
}
pub(crate) fn redact_line(raw: &str) -> String {
    let sc = |c: char| !c.is_ascii_alphanumeric() && !"+.-".contains(c);
    let mut out = String::with_capacity(raw.len());
    for tok in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if let Some(pos) = tok.find("://") {
            let st = tok[..pos]
                .rfind(sc)
                .map_or(0, |i| i + tok[i..].chars().next().map_or(1, char::len_utf8));
            if tok[st..pos].starts_with(|c: char| c.is_ascii_alphabetic()) {
                out.push_str(&tok[..st]);
                out.push_str("<url>");
                continue;
            }
        }
        out.push_str(tok);
    }
    spawn_core::redact::redact(&out)
}
pub(crate) fn emit_redacted(out: &Output, stdout_too: bool) {
    if stdout_too {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            println!("{}", redact_line(line));
        }
    }
    for line in String::from_utf8_lossy(&out.stderr).lines() {
        eprintln!("{}", redact_line(line));
    }
}
pub(crate) fn link_release_tag(link: &Path) -> Option<String> {
    let raw = is_sym(link).then(|| fs::read_link(link).ok()).flatten()?;
    let lossy = raw.to_string_lossy();
    let p = Path::new(lossy.trim_end_matches('/'));
    let (base, par) = (p.file_name()?.to_str()?, p.parent()?.file_name()?.to_str()?);
    (par == "releases" && valid_tag(base)).then(|| base.into())
}
pub(crate) fn atomic_symlink(target: &str, link: &Path) -> Result<(), String> {
    let par = link.parent().ok_or("no parent")?;
    let base = link
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("bad link")?;
    mkdir(par)?;
    let tmp = par.join(format!(".{base}.tmp.{}", tmp_id()));
    let _ = fs::remove_file(&tmp);
    symlink(target, &tmp).map_err(err("symlink"))?;
    fs::rename(&tmp, link).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {}: {e}", link.display())
    })
}
pub(crate) fn remove_tree(path: &Path) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !meta.file_type().is_dir() {
        return fs::remove_file(path).map_err(err("remove"));
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(m) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if m.file_type().is_dir() {
            let _ = chmod(&cur, m.permissions().mode() | 0o700);
            for (_, p) in dir_entries(&cur).unwrap_or_default() {
                stack.push(p);
            }
        } else if m.file_type().is_file() {
            let _ = chmod(&cur, m.permissions().mode() | 0o600);
        }
    }
    fs::remove_dir_all(path).map_err(err("remove_dir_all"))
}
pub(crate) fn sha256_bytes(data: &[u8]) -> String {
    spawn_node_proto::codec::sha256_hex(data)
}
pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    fs::read(path)
        .map(|b| sha256_bytes(&b))
        .map_err(err("read"))
}
pub(crate) fn read_upgrade_state(rsi: &Path) -> Result<Option<UpgradeState>, String> {
    let path = rsi.join("upgrade-state.json");
    if !is_reg(&path) {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(err("read state"))?;
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(err("parse state"))
}
pub(crate) fn write_upgrade_state(rsi: &Path, st: &UpgradeState) -> Result<(), String> {
    let body = serde_json::to_string_pretty(st).map_err(err("ser state"))?;
    atomic_write(&rsi.join("upgrade-state.json"), &format!("{body}\n"))
}
#[rustfmt::skip]
pub(crate) fn append_audit(
    rsi: &Path,
    st: &UpgradeState,
    actor: &str,
    event: &str,
    vers: (&str, &str),
    reason: &str,
) -> Result<(), String> {
    let val = json!({
        "update_id": st.update_id, "timestamp": st.updated_at, "timestamp_epoch": st.updated_at_epoch,
        "actor": actor, "event": event, "role": st.role, "from_version": vers.0, "to_version": vers.1,
        "reason": sanitize(reason),
    });
    let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK).bits().cast_signed();
    let mut f = OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(flags).open(rsi.join("upgrade-audit.jsonl")).map_err(err("audit"))?;
    ensure!(f.metadata().map_err(err("audit"))?.file_type().is_file(), "audit: upgrade-audit.jsonl is not a regular file");
    writeln!(f, "{val}").map_err(err("audit"))
}
pub(crate) fn record_event(
    rsi: &Path,
    st: &UpgradeState,
    actor: &str,
    vers: (&str, &str),
    reason: &str,
) -> Result<(), String> {
    write_upgrade_state(rsi, st)?;
    append_audit(rsi, st, actor, &st.status, vers, reason)
}
pub(crate) fn prune_old_releases(rsi: &Path, extra: &[&str]) -> Result<Vec<String>, String> {
    let rels = rsi.join("releases");
    if !is_dir(&rels) {
        return Ok(Vec::new());
    }
    let mut keep = BTreeSet::new();
    for lk in ["current", "previous"] {
        keep.extend(link_release_tag(&rsi.join(lk)));
    }
    for &t in extra {
        if valid_tag(t) {
            keep.insert(t.into());
        }
    }
    let sp = rsi.join("upgrade-state.json");
    if exists(&sp) {
        let raw = fs::read_to_string(&sp).ok();
        let Some(Value::Object(map)) = raw.and_then(|s| serde_json::from_str(&s).ok()) else {
            return Ok(Vec::new());
        };
        for k in ["current_version", "previous_version", "target_version"] {
            if let Some(t) = map.get(k).and_then(Value::as_str)
                && valid_tag(t)
            {
                keep.insert(t.into());
            }
        }
    }
    let (now, mut rows) = (now_epoch(), Vec::new());
    for (base, path) in dir_entries(&rels)? {
        if !base.starts_with('.') && is_dir(&path) && valid_tag(&base) {
            let m = fs::symlink_metadata(&path).and_then(|x| x.modified()).ok();
            let secs = m
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            rows.push((secs, base));
        }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (idx, (secs, base)) in rows.into_iter().enumerate() {
        if idx < 3 || (base.starts_with("pre-upgrade-") && now.saturating_sub(secs) <= 1_209_600) {
            keep.insert(base);
        }
    }
    let mut pruned = Vec::new();
    for (idx, sub) in [rels, rsi.join("web-extracted")].iter().enumerate() {
        if !is_dir(sub) {
            continue;
        }
        let real = fs::canonicalize(sub).map_err(err("canon"))?;
        for (base, path) in dir_entries(sub)? {
            let ok = !base.starts_with('.') && is_dir(&path) && valid_tag(&base);
            if ok
                && !keep.contains(&base)
                && fs::canonicalize(&path).ok() == Some(real.join(&base))
                && remove_tree(&path).is_ok()
                && idx == 0
            {
                pruned.push(base);
            }
        }
    }
    pruned.sort();
    Ok(pruned)
}

// --- Release checksum verification, tarball hygiene, web extraction & activation ---

pub(crate) fn valid_rel_path(rel: &str, ctx: &str, strict: bool) -> Result<(), String> {
    let ok = !strict || (!rel.is_empty() && rel != "." && !rel.ends_with('/'));
    ensure!(
        ok && !rel.starts_with('/') && !rel.contains('\\'),
        "{ctx} bad: {rel}"
    );
    for comp in Path::new(rel).components() {
        let ok =
            matches!(comp, Component::Normal(_)) || (!strict && matches!(comp, Component::CurDir));
        ensure!(ok, "{ctx} traversal: {rel}");
    }
    Ok(())
}
pub(crate) fn parse_sums(path: &Path, strict: bool) -> Result<Vec<(String, String)>, String> {
    ensure!(is_reg(path), "missing sums: {}", path.display());
    let raw = fs::read_to_string(path).map_err(err("read SHA256SUMS"))?;
    let (mut out, mut seen) = (Vec::new(), BTreeSet::new());
    for (idx, line) in raw.split('\n').enumerate() {
        let ln = idx + 1;
        if line.ends_with('\r') {
            ensure!(!strict, "SHA256SUMS:{ln} CR");
            continue;
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let b = line.as_bytes();
        let hex = b.len() >= 67 && b[..64].iter().all(u8::is_ascii_hexdigit);
        if !(hex && b[64] == b' ' && matches!(b[65], b' ' | b'*')) {
            ensure!(!strict, "SHA256SUMS:{ln} malformed");
            continue;
        }
        let rel = line[66..].trim_start_matches("./");
        if strict {
            valid_rel_path(rel, &format!("SHA256SUMS:{ln}"), true)?;
            ensure!(seen.insert(rel.to_string()), "SHA256SUMS:{ln} dup: {rel}");
        }
        out.push((line[..64].to_ascii_lowercase(), rel.into()));
    }
    Ok(out)
}
pub(crate) fn verify_sums(dir: &Path, sums: &Path) -> Result<BTreeSet<String>, String> {
    let real = fs::canonicalize(dir).map_err(err("canon"))?;
    let entries = parse_sums(sums, true)?;
    ensure!(!entries.is_empty(), "SHA256SUMS empty");
    let mut seen = BTreeSet::new();
    for (want, rel) in entries {
        let path = dir.join(&rel);
        ensure!(is_reg(&path), "SHA256SUMS missing: {rel}");
        let ok = fs::canonicalize(&path)
            .map_err(err("canon"))?
            .starts_with(&real);
        ensure!(ok, "path escape: {rel}");
        ensure!(sha256_file(&path)? == want, "checksum mismatch: {rel}");
        seen.insert(rel);
    }
    Ok(seen)
}
pub(crate) fn validate_tarball(tar: &Path) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    let out = cmd
        .env("LC_ALL", "C")
        .arg("-tvzf")
        .arg(tar)
        .output()
        .map_err(err("tar"))?;
    ensure!(out.status.success(), "bad tar {}", tar.display());
    let mut has_reg = false;
    for line in String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
    {
        let p: Vec<&str> = line.split_whitespace().collect();
        ensure!(p.len() >= 6 && p[0].len() >= 10, "bad tar listing");
        let (ft, perms, mp) = (p[0].as_bytes()[0], &p[0][1..10], p[5..].join(" "));
        let ok = (ft == b'-' || ft == b'd') && !perms.contains(['s', 'S']);
        ensure!(ok, "tar rejects: {mp}");
        has_reg |= ft == b'-';
        valid_rel_path(&mp, "web.tar.gz", false)?;
    }
    ensure!(has_reg, "web.tar.gz has no files");
    Ok(())
}
fn walk_web(rel_dir: &Path, dir: &Path, seen: Option<&BTreeSet<String>>) -> Result<(), String> {
    for (_, path) in dir_entries(dir)? {
        let meta = lstat(&path)?;
        let mode = meta.permissions().mode();
        let ok = !meta.file_type().is_symlink() && (mode & 0o6000) == 0;
        ensure!(ok, "web symlink/setuid");
        if meta.file_type().is_dir() {
            if seen.is_none() {
                chmod(&path, 0o755)?;
            }
            walk_web(rel_dir, &path, seen)?;
        } else if meta.file_type().is_file() {
            if let Some(set) = seen {
                let rel = path.strip_prefix(rel_dir).map_err(err("strip"))?;
                let key = rel.to_string_lossy().replace('\\', "/");
                ensure!(set.contains(&key), "unverified web");
            } else {
                ensure!(meta.nlink() == 1, "web hardlink");
                chmod(&path, if (mode & 0o111) != 0 { 0o755 } else { 0o644 })?;
            }
        } else {
            return Err(format!("non-regular in web/: {}", path.display()));
        }
    }
    Ok(())
}
pub(crate) fn verify_release(rsi: &Path, tag: &str, role: UpgradeRole) -> Result<(), String> {
    ensure!(valid_tag(tag), "invalid tag '{tag}'");
    verify_release_dir(&rsi.join("releases").join(tag), role)
}
pub(crate) fn verify_release_dir(rel: &Path, role: UpgradeRole) -> Result<(), String> {
    ensure!(is_dir(rel), "missing release {}", rel.display());
    let seen = verify_sums(rel, &rel.join("SHA256SUMS"))?;
    let has_sp = seen.contains("spawn") && is_exec(&rel.join("spawn"));
    ensure!(has_sp, "missing 'spawn'");
    let gw = seen.contains("spawn-node-gateway") && is_exec(&rel.join("spawn-node-gateway"));
    ensure!(!role.has_cp() || gw, "missing 'spawn-node-gateway'");
    for (base, path) in dir_entries(rel)? {
        if matches!(base.as_str(), "SHA256SUMS" | "web") {
            continue;
        }
        let meta = lstat(&path)?;
        let ex = (meta.permissions().mode() & 0o111) != 0;
        let ok_b = meta.file_type().is_file() && seen.contains(&base);
        ensure!(ok_b, "unverified entry: {base}");
        let kn = matches!(
            base.as_str(),
            "spawn-node-gateway" | "spawn-hc" | "spawn-node"
        );
        ensure!(!kn || (ex && meta.len() > 0), "bad binary '{base}'");
        let ok_e = base == "web.tar.gz" || !ex || meta.len() > 0;
        ensure!(ok_e, "empty executable '{base}'");
    }
    let has_tar = seen.contains("web.tar.gz");
    let has_dist = seen
        .iter()
        .any(|k| k.starts_with("web/dist/") || k == "web/index.html");
    ensure!(!role.has_cp() || has_tar || has_dist, "CP missing web");
    let (wdir, wtar) = (rel.join("web"), rel.join("web.tar.gz"));
    if has_tar {
        let mix = exists(&wdir) || seen.iter().any(|k| k.starts_with("web/"));
        ensure!(!mix, "mix web.tar.gz/web");
        return validate_tarball(&wtar);
    }
    ensure!(!exists(&wtar), "unlisted web.tar.gz");
    if !exists(&wdir) {
        return Ok(());
    }
    let ok_dist = !exists(&wdir.join("dist")) || is_dir(&wdir.join("dist"));
    ensure!(is_dir(&wdir) && ok_dist, "web must be real dir");
    walk_web(rel, &wdir, Some(&seen))
}
fn copy_regular_file(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = lstat(src)?;
    ensure!(
        meta.file_type().is_file(),
        "non-regular file: {}",
        src.display()
    );
    if let Some(par) = dst.parent() {
        mkdir(par)?;
    }
    fs::copy(src, dst).map_err(err("copy legacy file"))?;
    chmod(dst, meta.permissions().mode() & 0o777)
}
fn copy_legacy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    mkdir(dst)?;
    for (name, path) in dir_entries(src)? {
        let meta = lstat(&path)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "legacy symlink rejected: {}",
            path.display()
        );
        let out = dst.join(&name);
        if meta.file_type().is_dir() {
            copy_legacy_dir(&path, &out)?;
        } else if meta.file_type().is_file() {
            copy_regular_file(&path, &out)?;
        } else {
            return Err(format!("non-regular in legacy dir: {}", path.display()));
        }
    }
    Ok(())
}
fn collect_rel_files(root: &Path, cur: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for (_, path) in dir_entries(cur)? {
        let meta = lstat(&path)?;
        if meta.file_type().is_dir() {
            collect_rel_files(root, &path, out)?;
        } else if meta.file_type().is_file() {
            let rel = path.strip_prefix(root).map_err(err("strip"))?;
            let key = rel.to_string_lossy().replace('\\', "/");
            if key != "SHA256SUMS" {
                out.push(key);
            }
        }
    }
    Ok(())
}
pub(crate) fn snapshot_legacy_layout(rsi: &Path, ts: u64) -> Result<Option<String>, String> {
    if exists(&rsi.join("current")) {
        return Ok(None);
    }
    let bin_dir = rsi.join("bin");
    let mut bins = Vec::new();
    if is_dir(&bin_dir) {
        for (name, path) in dir_entries(&bin_dir)? {
            if is_reg(&path) {
                bins.push((name, path));
            }
        }
    }
    let web_dir = rsi.join("web");
    let has_web = is_dir(&web_dir);
    if bins.is_empty() && !has_web {
        return Ok(None);
    }
    let rels = rsi.join("releases");
    mkdir(&rels)?;
    let mut tag = format!("pre-upgrade-{ts}");
    if exists(&rels.join(&tag)) {
        tag = format!("pre-upgrade-{ts}-{}", tmp_id().replace('.', "-"));
    }
    let stage = rsi.join(format!(".legacy-snap-{tag}.{}", tmp_id()));
    let _ = remove_tree(&stage);
    mkdir(&stage)?;
    let copied = (|| -> Result<(), String> {
        for (name, src) in &bins {
            copy_regular_file(src, &stage.join(name))?;
        }
        if has_web {
            copy_legacy_dir(&web_dir, &stage.join("web"))?;
        }
        let mut files = Vec::new();
        collect_rel_files(&stage, &stage, &mut files)?;
        files.sort();
        ensure!(!files.is_empty(), "legacy snapshot empty");
        let mut sums = String::new();
        for rel in files {
            let _ = writeln!(sums, "{}  {rel}", sha256_file(&stage.join(&rel))?);
        }
        let sums_path = stage.join("SHA256SUMS");
        atomic_write(&sums_path, &sums)?;
        verify_sums(&stage, &sums_path)?;
        Ok(())
    })();
    if let Err(e) = copied {
        let _ = remove_tree(&stage);
        return Err(format!("snapshot legacy layout: {e}"));
    }
    fs::rename(&stage, rels.join(&tag)).map_err(|e| {
        let _ = remove_tree(&stage);
        format!("install legacy snapshot {tag}: {e}")
    })?;
    Ok(Some(tag))
}
pub(crate) fn prepare_web(rsi: &Path, tag: &str) -> Result<(), String> {
    let rel = rsi.join("releases").join(tag);
    let tar = rel.join("web.tar.gz");
    if is_reg(&tar) {
        let tmp = rsi.join(format!(".web-extract-{tag}.{}", tmp_id()));
        let _ = remove_tree(&tmp);
        mkdir(&tmp)?;
        chmod(&tmp, 0o755)?;
        if !tar_extract(&tar, &tmp)? || walk_web(&tmp, &tmp, None).is_err() {
            let _ = remove_tree(&tmp);
            return Err(format!("bad web tarball {}", tar.display()));
        }
        let kids = dir_entries(&tmp)?;
        let is_d = kids.len() == 1 && kids[0].0 == "dist" && is_dir(&kids[0].1);
        let payload = if is_d { &kids[0].1 } else { &tmp };
        let wroot = rsi.join("web-extracted");
        mkdir(&wroot)?;
        let target = wroot.join(tag);
        let _ = remove_tree(&target);
        fs::rename(payload, &target).map_err(err("install web"))?;
        let _ = remove_tree(&tmp);
    } else if is_dir(&rel.join("web")) {
        walk_web(&rel, &rel.join("web"), None)?;
    }
    Ok(())
}
pub(crate) fn list_release_bins(rel: &Path) -> Result<Vec<String>, String> {
    let (mut seen, mut out) = (BTreeSet::new(), Vec::new());
    for (_, name) in parse_sums(&rel.join("SHA256SUMS"), false)? {
        let ok = !name.is_empty() && !name.contains('/') && !name.starts_with('.');
        let skip = matches!(name.as_str(), "SHA256SUMS" | "web.tar.gz");
        if ok && !skip && seen.insert(name.clone()) && is_exec(&rel.join(&name)) {
            out.push(name);
        }
    }
    Ok(out)
}
pub(crate) fn release_web_target(rsi: &Path, tag: &str) -> Option<(String, PathBuf)> {
    let rel = rsi.join("releases").join(tag);
    let ex = rsi.join("web-extracted").join(tag);
    if is_reg(&rel.join("web.tar.gz")) && is_dir(&ex) {
        Some((format!("web-extracted/{tag}"), ex))
    } else if is_dir(&rel.join("web/dist")) && !is_reg(&rel.join("web/index.html")) {
        Some(("current/web/dist".into(), rel.join("web/dist")))
    } else if is_dir(&rel.join("web")) {
        Some(("current/web".into(), rel.join("web")))
    } else {
        None
    }
}
pub(crate) fn activate_release_links(
    rsi: &Path,
    tag: &str,
    update_prev: bool,
) -> Result<(), String> {
    let rel = rsi.join("releases").join(tag);
    ensure!(is_dir(&rel), "missing release {}", rel.display());
    let bins = list_release_bins(&rel)?;
    if update_prev
        && let Some(cur) = link_release_tag(&rsi.join("current"))
        && cur != tag
        && is_dir(&rsi.join("releases").join(&cur))
    {
        atomic_symlink(&format!("releases/{cur}"), &rsi.join("previous"))?;
    }
    atomic_symlink(&format!("releases/{tag}"), &rsi.join("current"))?;
    let bdir = rsi.join("bin");
    mkdir(&bdir)?;
    let bset: BTreeSet<&str> = bins.iter().map(String::as_str).collect();
    for bin in &bins {
        atomic_symlink(&format!("../current/{bin}"), &bdir.join(bin))?;
    }
    for (name, path) in dir_entries(&bdir).unwrap_or_default() {
        let tgt = format!("../current/{name}");
        let stale = !bset.contains(name.as_str()) && is_sym(&path);
        if stale && fs::read_link(&path).ok().as_deref() == Some(Path::new(&tgt)) {
            let _ = fs::remove_file(&path);
        }
    }
    let wl = rsi.join("web");
    if exists(&wl) && !is_sym(&wl) {
        let _ = remove_tree(&wl);
    }
    if let Some((link, _)) = release_web_target(rsi, tag) {
        atomic_symlink(&link, &wl)?;
    }
    Ok(())
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn append_audit_rejects_symlink_and_appends_regular() {
        let sc = crate::test_scratch::TestScratch::new("ops", "audit-nofollow");
        let (rsi, victim) = (sc.path().join("rsi"), sc.path().join("victim"));
        fs::create_dir_all(&rsi).unwrap(); fs::write(&victim, "keep").unwrap();
        let audit = rsi.join("upgrade-audit.jsonl"); symlink(&victim, &audit).unwrap();
        let st = UpgradeState::make("u1", "active", UpgradeRole::Unified, ("v1", "v2"), 1, &[]); assert!(append_audit(&rsi, &st, "tester", "ok", ("v1", "v2"), "why").is_err() && fs::read_to_string(&victim).unwrap() == "keep");
        fs::remove_file(&audit).unwrap(); for event in ["one", "two"] { append_audit(&rsi, &st, "tester", event, ("v1", "v2"), "why").unwrap(); }
        let text = fs::read_to_string(&audit).unwrap();
        assert!(text.lines().count() == 2 && text.lines().all(|l| serde_json::from_str::<Value>(l).is_ok()) && text.contains("\"event\":\"one\"") && text.contains("\"event\":\"two\""));
    }
}

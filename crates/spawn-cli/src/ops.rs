//! Native ops subcommands (`spawn ops maintenance|patrol|credential-health|relay|upgrade|watchdog|controller`).

macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(format!($($arg)+));
        }
    };
}
macro_rules! say {
    ($p:expr, $($arg:tt)+) => {
        println!("{}: {}", $p, crate::ops::upgrade_state::redact_line(&format!($($arg)+)))
    };
}
macro_rules! warn {
    ($p:expr, $($arg:tt)+) => {
        eprintln!("{}: {}", $p, crate::ops::upgrade_state::redact_line(&format!($($arg)+)))
    };
}

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::{fs, process::Command};

use crate::config::{env_value, home_dir};

pub(crate) mod controller;
mod credential_health;
mod maintenance;
mod patrol;
mod relay;
#[cfg(test)]
mod runtime_tests;
pub(crate) mod systemd;
pub(crate) mod upgrade;
pub(crate) mod upgrade_state;
#[cfg(test)]
mod upgrade_tests;
pub(crate) mod watchdog;

pub(crate) const USAGE: &str = "usage: spawn ops maintenance [--dry-run]\n       \
    spawn ops patrol [--snapshot-only]\n       \
    spawn ops credential-health [--manifest <path>] [--audit-keep-migration [--json]]\n       \
    spawn ops relay <jev|model>\n       \
    spawn ops upgrade --role <control-plane|worker-node|unified> (--version <tag> [--download] | --rollback)\n       \
    spawn ops watchdog [--rsi-dir <dir>] [--failure-threshold <N>] [--always-watch]\n       \
    spawn ops controller [--live-dir <dir>] <update|verify|gc|list|path> ...";

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    match args.split_first() {
        Some((v, r)) if v == "maintenance" => Ok(maintenance::run(r)),
        Some((v, r)) if v == "patrol" => patrol::run(r),
        Some((v, r)) if v == "credential-health" => credential_health::run(r),
        Some((v, r)) if v == "relay" => relay::run(r),
        Some((v, r)) if v == "upgrade" => Ok(upgrade::run(r)),
        Some((v, r)) if v == "watchdog" => watchdog::run(r),
        Some((v, r)) if v == "controller" => controller::run(r),
        Some((v, _)) if matches!(v.as_str(), "-h" | "--help") => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => {
            eprintln!("{USAGE}");
            Ok(2)
        }
    }
}

pub(super) fn cmd_out(prog: &str, args: &[&str]) -> String {
    let Ok(out) = Command::new(prog).args(args).output() else {
        return String::new();
    };
    String::from_utf8_lossy(&out.stdout).trim().into()
}

pub(super) fn ls(dir: &Path) -> Vec<PathBuf> {
    let it = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut out: Vec<_> = it.map(|entry| entry.path()).collect();
    out.sort();
    out
}

pub(super) fn nm(p: &Path) -> &str {
    p.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

pub(super) fn home() -> PathBuf {
    home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub(super) fn env_path(key: &str, def: PathBuf) -> PathBuf {
    env_value(key).map_or(def, PathBuf::from)
}

pub(super) fn expand_home(raw: &str) -> PathBuf {
    match raw.strip_prefix("~/").zip(home_dir()) {
        Some((rest, dir)) => dir.join(rest),
        None => PathBuf::from(raw),
    }
}

pub(super) fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".{}.tmp.{}", nm(path), std::process::id()));
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

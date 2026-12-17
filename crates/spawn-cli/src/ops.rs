//! Native ops subcommands (`spawn ops maintenance|patrol|credential-health|relay`).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::{fs, process::Command};

use crate::config::{env_value, home_dir};

mod credential_health;
mod maintenance;
mod patrol;
mod relay;
#[cfg(test)]
mod runtime_tests;

pub(crate) const USAGE: &str = "usage: spawn ops maintenance [--dry-run]\n       \
    spawn ops patrol [--snapshot-only]\n       \
    spawn ops credential-health [--manifest <path>] [--audit-keep-migration [--json]]\n       \
    spawn ops relay <jev|model>";

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    match args.split_first() {
        Some((v, r)) if v == "maintenance" => Ok(maintenance::run(r)),
        Some((v, r)) if v == "patrol" => patrol::run(r),
        Some((v, r)) if v == "credential-health" => credential_health::run(r),
        Some((v, r)) if v == "relay" => relay::run(r),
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

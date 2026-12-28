//! Retained gate logs under `<root>/no-verdict-logs/` and `<root>/gate-logs/`.

use std::io::{Read as _, Seek as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

pub(crate) const DIRECTORY: &str = "no-verdict-logs";
pub(crate) const KEEP: usize = 32;
pub(crate) const LOG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const GATE_LOGS: &str = "gate-logs";
pub(crate) const GATE_KEEP: usize = 200;
pub(crate) const GATE_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const GATE_FILES: [&str; 4] = ["stdout", "stderr", "verdict", "status"];

fn nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits().cast_signed()
}

pub(super) fn create_dir_0700(path: &Path) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?;
            if !meta.file_type().is_dir() || meta.uid() != rustix::process::geteuid().as_raw() {
                return Err(format!(
                    "{} is not a directory owned by this user",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) => Err(format!("create {}: {error}", path.display())),
    }
}

pub(crate) fn keep(
    root: &Path,
    request: i64,
    judging: Option<&str>,
    log: &str,
    keep: usize,
) -> Result<PathBuf, String> {
    let directory = root.join(DIRECTORY);
    create_dir_0700(&directory)?;
    let name = format!(
        "{:013}-request-{request}-{}.log",
        super::now_ms(),
        judging.unwrap_or("none")
    );
    let path = directory.join(&name);
    let temporary = directory.join(format!(".{name}.tmp"));
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nofollow())
            .open(&temporary)?;
        file.write_all(tail(log, LOG_BYTES).as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    };
    if let Err(error) = write() {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("write {}: {error}", path.display()));
    }
    prune(&directory, keep);
    Ok(path)
}

fn prune(directory: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut logs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ext = Path::new(&name).extension().and_then(|e| e.to_str());
        if name.starts_with('.') && ext == Some("tmp") {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 3600);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        } else if !name.starts_with('.') && ext == Some("log") {
            logs.push(name);
        }
    }
    logs.sort_unstable();
    for name in &logs[..logs.len().saturating_sub(keep)] {
        let _ = std::fs::remove_file(directory.join(name));
    }
}

pub(crate) fn keep_gate(
    root: &Path,
    judging: &str,
    gate: &Path,
    keep: usize,
    total: u64,
) -> Result<PathBuf, String> {
    let logs = root.join(GATE_LOGS);
    let judging_dir = logs.join(judging);
    let name = gate
        .file_name()
        .ok_or_else(|| format!("{} names no gate", gate.display()))?;
    let into = judging_dir.join(name);
    for directory in [&logs, &judging_dir, &into] {
        create_dir_0700(directory)?;
    }
    for file in GATE_FILES {
        let Ok(bytes) = read_tail(&gate.join(file), LOG_BYTES) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let path = into.join(file);
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(nofollow())
            .open(&path)
            .and_then(|mut out| out.write_all(tail(&text, LOG_BYTES).as_bytes()))
            .map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    let _ = std::fs::File::open(&judging_dir)
        .and_then(|dir| dir.set_modified(std::time::SystemTime::now()));
    prune_gates(&logs, judging, keep, total);
    Ok(judging_dir)
}

fn prune_gates(logs: &Path, current: &str, keep: usize, total: u64) {
    let Ok(entries) = std::fs::read_dir(logs) else {
        return;
    };
    let mut judgings: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
        .map(|e| {
            let at = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (
                at,
                e.file_name().to_string_lossy().into_owned(),
                size(&e.path()),
            )
        })
        .collect();
    judgings.sort_unstable();
    let mut held: u64 = judgings.iter().map(|(_, _, b)| b).sum();
    let mut left = judgings.len();
    for (_, name, bytes) in &judgings {
        if left <= keep && held <= total {
            break;
        }
        if name == current {
            continue;
        }
        let _ = std::fs::remove_dir_all(logs.join(name));
        held = held.saturating_sub(*bytes);
        left -= 1;
    }
}

pub(super) fn read_tail(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let limit = u64::try_from(limit).unwrap_or(u64::MAX);
    if length > limit {
        file.seek(std::io::SeekFrom::Start(length - limit))?;
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return std::fs::metadata(path).map_or(0, |m| m.len());
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(kind) if kind.is_dir() => size(&e.path()),
            _ => e.metadata().map_or(0, |m| m.len()),
        })
        .sum()
}

pub(super) fn tail(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("spawn-retained-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        root
    }

    /// A gate directory with its files, as gate/runner.rs leaves it.
    fn gate(parent: &Path, name: &str, stdout: &str) -> PathBuf {
        let gate = parent.join(name);
        std::fs::create_dir_all(&gate).expect("gate");
        std::fs::write(gate.join("stdout"), stdout).expect("stdout");
        std::fs::write(gate.join("stderr"), "warn\n").expect("stderr");
        std::fs::write(gate.join("verdict"), "{}\n").expect("verdict");
        std::fs::write(gate.join("env"), "SECRET=x\n").expect("env");
        gate
    }

    #[test]
    fn gate_logs_keep_the_newest_judgings_by_count_and_by_bytes() {
        let root = root("gate-cap");
        let source = gate(&root, "spawn-gate-1-c-0", &"x".repeat(1000));
        for judging in ["0001", "0002", "0003", "0004", "0005"] {
            keep_gate(&root, judging, &source, 3, u64::MAX).expect("kept");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let left = |root: &Path| {
            let mut left: Vec<String> = std::fs::read_dir(root.join(GATE_LOGS))
                .expect("logs")
                .map(|entry| {
                    entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .to_string()
                })
                .collect();
            left.sort();
            left
        };
        assert_eq!(
            left(&root),
            ["0003", "0004", "0005"],
            "the newest 3 by count"
        );
        // Each judging holds about 1 kB: a 2.5 kB total keeps the newest two.
        keep_gate(&root, "0006", &source, 10, 2500).expect("kept");
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(left(&root), ["0005", "0006"], "the newest within the bytes");
        // The newest is kept even alone over the total.
        keep_gate(&root, "0007", &source, 10, 10).expect("kept");
        assert_eq!(left(&root), ["0007"]);
        // A long judging (an early id) whose gate is kept last is the newest:
        // the one kept longest ago goes, not the one with the smallest id.
        std::thread::sleep(std::time::Duration::from_millis(20));
        keep_gate(&root, "0009", &source, 2, u64::MAX).expect("kept");
        std::thread::sleep(std::time::Duration::from_millis(20));
        keep_gate(&root, "0001", &source, 2, u64::MAX).expect("kept");
        assert_eq!(
            left(&root),
            ["0001", "0009"],
            "0007, kept longest ago, went"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        keep_gate(&root, "0010", &source, 2, u64::MAX).expect("kept");
        assert_eq!(
            left(&root),
            ["0001", "0010"],
            "0009 was kept before 0001: it goes, though its id is later"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_directory_keeps_only_the_newest_and_each_log_its_end() {
        let root = root("cap");
        let mut kept = Vec::new();
        for request in 0..7 {
            kept.push(keep(&root, request, None, &format!("log {request}\n"), 3).expect("kept"));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let mut left: Vec<_> = std::fs::read_dir(root.join(DIRECTORY))
            .expect("dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        left.sort();
        assert_eq!(left, kept[4..].to_vec(), "the newest 3, nothing else");
        // One byte over, the cut falls inside the two-byte é: it moves past it.
        let long = format!("é{}the end\n", "b".repeat(LOG_BYTES - 9));
        assert_eq!(long.len(), LOG_BYTES + 1);
        let path = keep(&root, 9, None, &long, 3).expect("kept");
        let text = std::fs::read_to_string(&path).expect("read, as UTF-8");
        assert_eq!(text.len(), LOG_BYTES - 1, "cut at the character boundary");
        assert!(text.ends_with("the end\n"), "its end kept");
        assert_eq!(
            std::fs::read_dir(root.join(DIRECTORY))
                .expect("dir")
                .count(),
            3
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

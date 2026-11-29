//! What release GC must keep: it yields to a running self-upgrade (the
//! non-blocking `self-upgrade.lock`), and it keeps every tag the `current`,
//! `previous` and `web` links and `upgrade-state.json` name.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Component, Path};

use serde_json::Value;

pub(super) enum TryLockOutcome {
    Busy,
    Error(String),
}

pub(super) fn try_lock_self_upgrade(
    rsi_dir: &Path,
    apply: bool,
) -> Result<Option<File>, TryLockOutcome> {
    let lock_path = rsi_dir.join("self-upgrade.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(TryLockOutcome::Error(format!(
                "refusing symlink lock file {}",
                lock_path.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !apply => {
            return Ok(None);
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(TryLockOutcome::Error(format!(
                "stat {}: {err}",
                lock_path.display()
            )));
        }
        _ => {}
    }

    let file = if apply {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
    } else {
        OpenOptions::new().read(true).write(true).open(&lock_path)
    }
    .map_err(|err| TryLockOutcome::Error(format!("open {}: {err}", lock_path.display())))?;

    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Err(TryLockOutcome::Busy),
        Err(TryLockError::Error(err)) => Err(TryLockOutcome::Error(format!(
            "flock {}: {err}",
            lock_path.display()
        ))),
    }
}

fn extract_tag_after_segment(path: &Path, segment: &str) -> Option<String> {
    let comps: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str().map(str::to_string),
            _ => None,
        })
        .collect();
    for (idx, comp) in comps.iter().enumerate() {
        if comp == segment
            && let Some(tag) = comps.get(idx + 1)
            && !tag.is_empty()
            && !tag.starts_with('.')
        {
            return Some(tag.clone());
        }
    }
    None
}

pub(super) fn collect_symlink_release_tags(
    rsi_dir: &Path,
    canonical_rsi: &Path,
    retained: &mut BTreeSet<String>,
) {
    for link_name in ["current", "previous", "web"] {
        let link_path = rsi_dir.join(link_name);
        let Ok(meta) = fs::symlink_metadata(&link_path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        if let Ok(raw_target) = fs::read_link(&link_path) {
            if let Some(tag) = extract_tag_after_segment(&raw_target, "releases") {
                retained.insert(tag);
            }
            if let Some(tag) = extract_tag_after_segment(&raw_target, "web-extracted") {
                retained.insert(tag);
            }
        }
        if let Ok(canon_target) = fs::canonicalize(&link_path)
            && canon_target.starts_with(canonical_rsi)
        {
            if let Some(tag) = extract_tag_after_segment(&canon_target, "releases") {
                retained.insert(tag);
            }
            if let Some(tag) = extract_tag_after_segment(&canon_target, "web-extracted") {
                retained.insert(tag);
            }
        }
    }
}

pub(super) fn read_upgrade_state_tags(
    rsi_dir: &Path,
    retained: &mut BTreeSet<String>,
) -> Result<bool, String> {
    let state_path = rsi_dir.join("upgrade-state.json");
    let meta = match fs::symlink_metadata(&state_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(format!("stat {}: {err}", state_path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 1_048_576 {
        return Ok(false);
    }
    let Ok(raw) = fs::read_to_string(&state_path) else {
        return Ok(false);
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(false);
    };
    for key in ["current_version", "previous_version", "target_version"] {
        if let Some(Value::String(tag)) = map.get(key) {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                retained.insert(trimmed.to_string());
            }
        }
    }
    Ok(true)
}

pub(super) fn is_valid_dir_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        && fs::metadata(path).is_ok_and(|m| m.is_dir())
}

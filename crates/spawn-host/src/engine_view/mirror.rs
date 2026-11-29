//! The read-only mirror of `/` that makes room for a canonical workspace
//! path missing on the host.

use std::path::{Path, PathBuf};

use super::paths::path_word;

pub(super) fn emit_root_mirror_for_target(
    words: &mut Vec<String>,
    target: &Path,
) -> Result<(), String> {
    use std::path::Component;
    let parts: Vec<std::ffi::OsString> = target
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .collect();
    let refs: Vec<&std::ffi::OsStr> = parts.iter().map(std::ffi::OsString::as_os_str).collect();
    mirror_dir_for_target(words, Path::new("/"), &refs)
}

fn mirror_dir_for_target(
    words: &mut Vec<String>,
    dir: &Path,
    remaining: &[&std::ffi::OsStr],
) -> Result<(), String> {
    if remaining.is_empty() {
        words.extend(["--dir".to_string(), path_word(dir)]);
        return Ok(());
    }
    if dir != Path::new("/") {
        words.extend(["--dir".to_string(), path_word(dir)]);
    }
    words.extend(["--tmpfs".to_string(), path_word(dir)]);
    let is_root = dir == Path::new("/");
    let mut entries: Vec<(std::ffi::OsString, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|error| format!("read {}: {error}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| (entry.file_name(), entry.path()))
        .collect();
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let head = remaining[0];
    for (name, path) in entries {
        if name.as_os_str() == head || (is_root && (name == "dev" || name == "proc")) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if let Ok(link_target) = std::fs::read_link(&path) {
                words.extend([
                    "--symlink".to_string(),
                    path_word(&link_target),
                    path_word(&path),
                ]);
            }
        } else {
            words.extend([
                "--ro-bind-try".to_string(),
                path_word(&path),
                path_word(&path),
            ]);
        }
    }
    let next = dir.join(head);
    if is_root {
        words.extend([
            "--dir".to_string(),
            "/dev".to_string(),
            "--dir".to_string(),
            "/proc".to_string(),
        ]);
    }
    if remaining.len() == 1 {
        words.extend(["--dir".to_string(), path_word(&next)]);
    } else if std::fs::symlink_metadata(&next).is_ok_and(|meta| meta.is_dir()) {
        mirror_dir_for_target(words, &next, &remaining[1..])?;
    } else {
        let mut cur = dir.to_path_buf();
        for comp in remaining {
            cur.push(comp);
            words.extend(["--dir".to_string(), path_word(&cur)]);
        }
    }
    words.extend(["--remount-ro".to_string(), path_word(dir)]);
    Ok(())
}

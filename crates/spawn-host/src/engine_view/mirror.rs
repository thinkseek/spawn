//! The read-only mirror of `/` that makes room for a canonical workspace
//! path missing on the host.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::sandbox_wire::{WireMount, emit_mount_args_os};

pub(super) fn emit_root_mirror_for_target(
    words: &mut Vec<OsString>,
    target: &Path,
) -> Result<(), String> {
    use std::path::Component;
    let parts: Vec<OsString> = target
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .collect();
    let refs: Vec<&std::ffi::OsStr> = parts.iter().map(OsString::as_os_str).collect();
    let mut mounts = Vec::new();
    mirror_dir_for_target(&mut mounts, Path::new("/"), &refs)?;
    emit_mount_args_os(&mounts, words).map_err(|err| err.to_string())?;
    Ok(())
}

fn mirror_dir_for_target(
    mounts: &mut Vec<WireMount>,
    dir: &Path,
    remaining: &[&std::ffi::OsStr],
) -> Result<(), String> {
    if remaining.is_empty() {
        mounts.push(WireMount::Dir {
            dst: dir.to_path_buf(),
        });
        return Ok(());
    }
    if dir != Path::new("/") {
        mounts.push(WireMount::Dir {
            dst: dir.to_path_buf(),
        });
    }
    mounts.push(WireMount::Tmpfs {
        dst: dir.to_path_buf(),
        size_bytes: None,
    });
    let is_root = dir == Path::new("/");
    let mut entries: Vec<(OsString, PathBuf)> = std::fs::read_dir(dir)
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
                // The target stays a raw PathBuf: non-UTF-8 symlink targets
                // must reach the OsString argv unchanged.
                mounts.push(WireMount::Symlink {
                    target: link_target,
                    link: path,
                });
            }
        } else {
            mounts.push(WireMount::RoBindTry {
                src: path.clone(),
                dst: path,
            });
        }
    }
    let next = dir.join(head);
    if is_root {
        mounts.push(WireMount::Dir {
            dst: PathBuf::from("/dev"),
        });
        mounts.push(WireMount::Dir {
            dst: PathBuf::from("/proc"),
        });
    }
    if remaining.len() == 1 {
        mounts.push(WireMount::Dir { dst: next });
    } else if std::fs::symlink_metadata(&next).is_ok_and(|meta| meta.is_dir()) {
        mirror_dir_for_target(mounts, &next, &remaining[1..])?;
    } else {
        let mut cur = dir.to_path_buf();
        for comp in remaining {
            cur.push(comp);
            mounts.push(WireMount::Dir { dst: cur.clone() });
        }
    }
    mounts.push(WireMount::RemountRo {
        dst: dir.to_path_buf(),
    });
    Ok(())
}

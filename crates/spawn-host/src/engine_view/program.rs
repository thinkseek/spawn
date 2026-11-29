//! Finding programs on `PATH` and the read-only binds of a program's
//! symbolic-link chain.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::paths::prospective_canonical;

pub(super) fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
}

pub(super) fn find_program_entry(program: &str, path_env: Option<&str>) -> Option<PathBuf> {
    if program.contains('/') {
        let path = PathBuf::from(program);
        return is_executable(&path).then_some(path);
    }
    let path_os = path_env.map(std::ffi::OsString::from)?;
    std::env::split_paths(&path_os)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

/// `program` as a path: itself when it names one, else the first
/// executable of that name on `path_env`, canonical.
pub(super) fn find_program(program: &str, path_env: Option<&str>) -> Option<PathBuf> {
    find_program_entry(program, path_env)
        .map(|found| std::fs::canonicalize(&found).unwrap_or(found))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

pub(super) fn collect_program_ro_binds(
    prog: &Path,
    canon: &Path,
    safe: &dyn Fn(&Path) -> bool,
) -> Vec<(PathBuf, PathBuf)> {
    let mut binds: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut push_dest = |dest: PathBuf| {
        if safe(&dest) && !binds.iter().any(|(_, existing)| existing == &dest) {
            binds.push((canon.to_path_buf(), dest));
        }
    };
    push_dest(canon.to_path_buf());
    let mut cur = prog.to_path_buf();
    for _ in 0..16 {
        if let (Some(parent), Some(name)) = (cur.parent(), cur.file_name())
            && let Ok(canon_parent) = std::fs::canonicalize(parent)
        {
            push_dest(canon_parent.join(name));
        }
        if let Ok(prosp) = prospective_canonical(&cur) {
            push_dest(prosp);
        }
        push_dest(cur.clone());
        let Ok(target) = std::fs::read_link(&cur) else {
            break;
        };
        let next = if target.is_absolute() {
            target
        } else {
            cur.parent().unwrap_or_else(|| Path::new("/")).join(target)
        };
        cur = lexical_normalize(&next);
    }
    binds
}

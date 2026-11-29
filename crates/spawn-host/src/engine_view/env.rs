//! Reading the view's settings from environment values.

use std::path::PathBuf;

use super::policy::ExtraMount;
use super::program::find_program_entry;

pub(super) fn trim_trailing_slash(raw: &str) -> &str {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

pub(super) fn clean_dir_env(lookup: &dyn Fn(&str) -> Option<String>, var: &str) -> Option<PathBuf> {
    lookup(var)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(trim_trailing_slash(&value)))
}

pub(super) fn resolve_program_env(
    lookup: &dyn Fn(&str) -> Option<String>,
    var: &str,
    default_cmd: &str,
) -> Option<PathBuf> {
    let cmd = lookup(var)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_cmd.to_string());
    find_program_entry(&cmd, lookup("PATH").as_deref())
}

/// Parse `SPAWN_ENGINE_VIEW_WRITABLE` entries separated by `,` (or legacy `:`
/// when neither `:ro` nor `:rw` suffix is given), defaulting to `:rw`.
#[must_use]
pub fn parse_extra_mounts(raw: &str) -> Vec<ExtraMount> {
    let mut mounts = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(path) = entry.strip_suffix(":ro") {
            let trimmed = trim_trailing_slash(path.trim());
            if !trimmed.is_empty() {
                mounts.push(ExtraMount {
                    path: PathBuf::from(trimmed),
                    writable: false,
                });
            }
        } else if let Some(path) = entry.strip_suffix(":rw") {
            let trimmed = trim_trailing_slash(path.trim());
            if !trimmed.is_empty() {
                mounts.push(ExtraMount {
                    path: PathBuf::from(trimmed),
                    writable: true,
                });
            }
        } else {
            for part in entry.split(':').map(str::trim).filter(|s| !s.is_empty()) {
                mounts.push(ExtraMount {
                    path: PathBuf::from(trim_trailing_slash(part)),
                    writable: true,
                });
            }
        }
    }
    mounts
}

/// Parse `SPAWN_SANDBOX_INHERIT_HOST_PATHS` entries separated by `,` or `:`.
#[must_use]
pub(super) fn parse_inherit_host_paths(raw: &str) -> Vec<PathBuf> {
    raw.split([',', ':'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(trim_trailing_slash)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

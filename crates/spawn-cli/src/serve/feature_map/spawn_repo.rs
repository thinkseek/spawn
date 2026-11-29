//! Whether a mission tracks Spawn's own repository
//! ([`is_spawn_repo_mission_with`]), by its GitHub remote or the canonical
//! local bare repository.

use std::path::{Path, PathBuf};

use serde_json::Value;

fn has_spawn_github_path(path: &str) -> bool {
    if path.contains('?') || path.contains('#') {
        return false;
    }
    let clean = path.strip_suffix('/').unwrap_or(path);
    clean.eq_ignore_ascii_case("thinkseek/spawn")
        || clean.eq_ignore_ascii_case("thinkseek/spawn.git")
}

fn strip_single_userinfo(authority: &str) -> Option<&str> {
    match authority.split_once('@') {
        Some((user, host_port)) => {
            (!user.is_empty() && !host_port.contains('@')).then_some(host_port)
        }
        None => Some(authority),
    }
}

fn is_spawn_remote_url(raw: &str) -> bool {
    if let Some((scheme, rest)) = raw.split_once("://") {
        let default_port = match scheme.to_ascii_lowercase().as_str() {
            "https" | "git+https" => 443u16,
            "http" => 80,
            "ssh" | "git+ssh" => 22,
            "git" => 9418,
            _ => return false,
        };
        if rest.contains('?') || rest.contains('#') {
            return false;
        }
        let Some((authority, path)) = rest.split_once('/') else {
            return false;
        };
        let Some(host_port) = strip_single_userinfo(authority) else {
            return false;
        };
        if host_port.contains('[') || host_port.contains(']') {
            return false;
        }
        let host = match host_port.split_once(':') {
            Some((host, port_str)) => {
                if port_str.is_empty()
                    || port_str.contains(':')
                    || port_str.parse::<u16>().ok() != Some(default_port)
                {
                    return false;
                }
                host
            }
            None => host_port,
        };
        return host.eq_ignore_ascii_case("github.com") && has_spawn_github_path(path);
    }

    // SCP-like SSH syntax: `[user@]github.com:thinkseek/spawn[.git]`
    if raw.starts_with('/') || raw.starts_with('.') || raw.starts_with('~') {
        return false;
    }
    let Some((host_part, path_part)) = raw.split_once(':') else {
        return false;
    };
    if host_part.contains('/') {
        return false;
    }
    let Some(host) = strip_single_userinfo(host_part) else {
        return false;
    };
    host.eq_ignore_ascii_case("github.com") && has_spawn_github_path(path_part)
}

fn normalize_abs_lexical_path(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return None;
    }
    let mut out = PathBuf::from("/");
    for comp in components {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => out.push(seg),
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn is_canonical_local_spawn_repo(raw: &str, canonical_spawn_repo: Option<&Path>) -> bool {
    let Some(canonical) = canonical_spawn_repo else {
        return false;
    };
    if raw.contains("://") || !raw.starts_with('/') {
        return false;
    }
    let candidate = Path::new(raw);
    if let (Some(norm_cand), Some(norm_canon)) = (
        normalize_abs_lexical_path(candidate),
        normalize_abs_lexical_path(canonical),
    ) && norm_cand == norm_canon
    {
        return true;
    }
    if let (Ok(canon_cand), Ok(canon_expected)) = (
        std::fs::canonicalize(candidate),
        std::fs::canonicalize(canonical),
    ) {
        return canon_cand == canon_expected;
    }
    false
}

fn source_is_spawn_repo(raw: &str, canonical_spawn_repo: Option<&Path>) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    is_spawn_remote_url(trimmed) || is_canonical_local_spawn_repo(trimmed, canonical_spawn_repo)
}

/// Whether `mission` tracks `thinkseek/spawn` itself (by parsed `github.com`
/// remote URL or exact match against `canonical_spawn_repo`), and is therefore
/// eligible for read-only `SPAWN_FEATURE_REGISTRY` control-plane fallback.
pub(in crate::serve) fn is_spawn_repo_mission_with(
    mission: &Value,
    canonical_spawn_repo: Option<&Path>,
) -> bool {
    mission["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|source| source_is_spawn_repo(source, canonical_spawn_repo))
}

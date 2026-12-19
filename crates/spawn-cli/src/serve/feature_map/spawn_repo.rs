//! Whether a mission tracks Spawn's own repository.

use std::path::{Component, Path, PathBuf};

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
    if raw.starts_with('/') || raw.starts_with('.') || raw.starts_with('~') {
        return false;
    }
    let Some((host_part, path_part)) = raw.split_once(':') else {
        return false;
    };
    !host_part.contains('/')
        && strip_single_userinfo(host_part).is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
        && has_spawn_github_path(path_part)
}

fn normalize_abs_lexical_path(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return None;
    }
    let mut out = PathBuf::from("/");
    for comp in components {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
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
    if let (Some(a), Some(b)) = (
        normalize_abs_lexical_path(candidate),
        normalize_abs_lexical_path(canonical),
    ) && a == b
    {
        return true;
    }
    matches!(
        (std::fs::canonicalize(candidate), std::fs::canonicalize(canonical)),
        (Ok(a), Ok(b)) if a == b
    )
}

fn is_configured_graft_spawn_url(raw: &str, graft_base: Option<&str>) -> bool {
    let Some(base) = graft_base
        .map(|b| b.trim().trim_end_matches('/'))
        .filter(|b| !b.is_empty())
    else {
        return false;
    };
    if let Some(rest) = raw.strip_prefix(base).and_then(|s| s.strip_prefix('/')) {
        return has_spawn_github_path(rest);
    }
    let Some(graft_host) = extract_url_host(base) else {
        return false;
    };
    if let Some((scheme, rest)) = raw.split_once("://") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "ssh" | "git+ssh") {
            return false;
        }
        if rest.contains('?') || rest.contains('#') {
            return false;
        }
        let Some((authority, path)) = rest.split_once('/') else {
            return false;
        };
        let Some(host_port) = strip_single_userinfo(authority) else {
            return false;
        };
        let host = host_port.split_once(':').map_or(host_port, |(h, _)| h);
        return host.eq_ignore_ascii_case(graft_host) && has_spawn_github_path(path);
    }
    if let Some((host_part, path_part)) = raw.split_once(':')
        && !host_part.contains('/')
        && strip_single_userinfo(host_part).is_some_and(|h| h.eq_ignore_ascii_case(graft_host))
    {
        return has_spawn_github_path(path_part);
    }
    false
}

fn extract_url_host(base: &str) -> Option<&str> {
    let (_, rest) = base.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.starts_with('[') {
        let end = authority.find(']')?;
        return Some(&authority[1..end]);
    }
    Some(authority.split(':').next().unwrap_or(authority))
}

fn configured_graft_base() -> Option<String> {
    let raw = crate::config::env_value(crate::integrate::remote::GRAFT_CONFIG_ENV)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    crate::integrate::remote::load_graft_config(trimmed)
        .ok()
        .map(|cfg| cfg.url)
}

fn source_is_spawn_repo_with_graft(
    raw: &str,
    canonical_spawn_repo: Option<&Path>,
    graft_base: Option<&str>,
) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && !trimmed.bytes().any(|b| b.is_ascii_whitespace())
        && (is_spawn_remote_url(trimmed)
            || is_configured_graft_spawn_url(trimmed, graft_base)
            || is_canonical_local_spawn_repo(trimmed, canonical_spawn_repo))
}

pub(in crate::serve) fn is_spawn_repo_mission_with(
    mission: &Value,
    canonical_spawn_repo: Option<&Path>,
) -> bool {
    let graft_base = configured_graft_base();
    mission["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|source| {
            source_is_spawn_repo_with_graft(source, canonical_spawn_repo, graft_base.as_deref())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_configured_graft_urls_without_allowing_arbitrary_hosts() {
        let https_base = Some("https://graft.flora.chat");
        assert!(source_is_spawn_repo_with_graft(
            "https://graft.flora.chat/thinkseek/spawn.git",
            None,
            https_base,
        ));
        assert!(source_is_spawn_repo_with_graft(
            "https://graft.flora.chat/thinkseek/spawn",
            None,
            https_base,
        ));
        assert!(source_is_spawn_repo_with_graft(
            "ssh://git@graft.flora.chat/thinkseek/spawn.git",
            None,
            https_base,
        ));
        assert!(source_is_spawn_repo_with_graft(
            "git@graft.flora.chat:thinkseek/spawn.git",
            None,
            https_base,
        ));
        assert!(source_is_spawn_repo_with_graft(
            "http://127.0.0.1:8420/thinkseek/spawn.git",
            None,
            Some("http://127.0.0.1:8420"),
        ));
        // Unconfigured third-party host, query string, and other repos stay rejected.
        assert!(!source_is_spawn_repo_with_graft(
            "https://evil.example.com/thinkseek/spawn.git",
            None,
            https_base,
        ));
        assert!(!source_is_spawn_repo_with_graft(
            "https://graft.flora.chat/thinkseek/spawn.git?foo=1",
            None,
            https_base,
        ));
        assert!(!source_is_spawn_repo_with_graft(
            "https://graft.flora.chat/nwverse/persona.git",
            None,
            https_base,
        ));
        // GitHub URL continues working when no Graft config is set.
        assert!(source_is_spawn_repo_with_graft(
            "https://github.com/thinkseek/spawn.git",
            None,
            None,
        ));
    }
}

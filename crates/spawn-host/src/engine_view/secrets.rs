//! What looks like a secret: paths and `.gitconfig` contents.

use std::path::Path;

pub(super) fn is_secret_candidate(path: &Path) -> bool {
    for comp in path.components() {
        let std::path::Component::Normal(os) = comp else {
            continue;
        };
        let lower = os.to_string_lossy().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            ".ssh"
                | ".gnupg"
                | ".aws"
                | ".kube"
                | ".docker"
                | ".codex"
                | ".git-credentials"
                | ".pgpass"
                | ".netrc"
                | ".claude.json"
                | "antigravity-oauth-token"
        ) {
            return true;
        }
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let has_secret_ext = Path::new(&lower)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "env" | "pem" | "key" | "p12" | "pfx" | "kdbx"));
    lower == ".env"
        || lower.starts_with(".env.")
        || has_secret_ext
        || matches!(
            lower.as_str(),
            "env.sh"
                | "auth.json"
                | "credentials"
                | "credentials.toml"
                | "credentials.json"
                | ".credentials.json"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | ".npmrc"
                | ".pypirc"
                | "antigravity-oauth-token"
                | "oauth_creds.json"
                | "google_accounts.json"
        )
}

pub(super) fn dir_has_direct_secret_entry(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| is_secret_candidate(&entry.path()))
}

fn has_url_userinfo(line: &str) -> bool {
    let mut rest = line;
    while let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        let authority = after
            .split(['/', '?', '#', '"', '\'', ' ', '\t', '\\'])
            .next()
            .unwrap_or("");
        if authority.contains('@') {
            return true;
        }
        rest = after;
    }
    false
}

/// Reject `.gitconfig` files that embed URL credentials, auth headers, or inline
/// passwords/tokens so safe `[user]` / `[alias]` / `[core]` config can be
/// inherited read-only without leaking secrets.
#[must_use]
pub fn gitconfig_has_no_inline_secrets(contents: &str) -> bool {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if has_url_userinfo(&lower)
            || lower.contains("extraheader")
            || lower.contains("authorization:")
            || lower.contains("bearer ")
            || lower.contains("ghp_")
            || lower.contains("github_pat_")
            || lower.contains("sk-ant-")
            || lower.contains("sk-proj-")
        {
            return false;
        }
        if let Some((key, value)) = lower.split_once('=') {
            let key = key.trim();
            let value = value.trim();
            if ["password", "token", "secret", "apikey", "api_key"]
                .iter()
                .any(|kw| key.contains(kw))
            {
                return false;
            }
            if (key == "helper" || key.ends_with(".helper")) && value.starts_with('!') {
                return false;
            }
        }
    }
    true
}

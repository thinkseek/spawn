//! Leaked test schemas detection and first-sight tracking.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

const IDLE_MS: i64 = 86_400_000;
pub(super) const SEEN_FILE: &str = crate::storage::TEST_SCHEMAS_SEEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UrlFile {
    pub(super) name: String,
    pub(super) path: PathBuf,
}

pub(super) fn url_from_file_with(
    path: &Path,
    live: Option<&str>,
    uid: u32,
    defaults: &spawn_postgres::LibpqDefaults,
) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt as _;

    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot be read: {}", error.kind()))?;
    if !meta.file_type().is_file() {
        return Err("not a regular file".to_string());
    }
    if meta.uid() != uid {
        return Err("not owned by this user".to_string());
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o600 {
        return Err(format!("mode {mode:04o}, not 0600"));
    }
    let url = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot be read: {}", error.kind()))?
        .trim()
        .to_string();
    let named = spawn_postgres::database_identity_with_defaults(&url, defaults)?;
    if !named.is_local() {
        return Err("names a host that is not this one's (a local socket or loopback)".to_string());
    }
    if live
        .and_then(|live| spawn_postgres::database_identity_with_defaults(live, defaults).ok())
        .is_some_and(|live| live == named)
    {
        return Err("names the live database".to_string());
    }
    Ok(url)
}

#[cfg(test)]
pub(super) fn url_from_file(path: &Path, live: Option<&str>, uid: u32) -> Result<String, String> {
    url_from_file_with(path, live, uid, &spawn_postgres::LibpqDefaults::default())
}

pub(super) fn pid_of(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("spawn_test_")?.split('_').next()?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

pub(super) fn made_at(comment: &Value) -> Option<i64> {
    serde_json::from_str::<Value>(comment.as_str()?).ok()?["made_at_ms"].as_i64()
}

pub(super) fn pid_runs(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn seen_key(server: &str, schema: &str) -> String {
    format!("{server}/{schema}")
}

pub(super) fn update_seen(
    seen: &mut BTreeMap<String, i64>,
    server: &str,
    names: &[&str],
    now_ms: i64,
) -> bool {
    let prefix = format!("{server}/");
    let present: std::collections::BTreeSet<String> =
        names.iter().map(|n| seen_key(server, n)).collect();
    let before = seen.len();
    seen.retain(|k, _| !k.starts_with(&prefix) || present.contains(k));
    let mut changed = seen.len() != before;
    for key in present {
        if let std::collections::btree_map::Entry::Vacant(slot) = seen.entry(key) {
            slot.insert(now_ms);
            changed = true;
        }
    }
    changed
}

pub(super) fn leaked(
    schemas: &[Value],
    server: &str,
    seen: &BTreeMap<String, i64>,
    now_ms: i64,
    runs: &dyn Fn(u32) -> bool,
) -> u64 {
    let count = schemas
        .iter()
        .filter(|schema| {
            let Some(name) = schema["name"].as_str() else {
                return false;
            };
            if schema["held"].as_bool() != Some(false) || pid_of(name).is_some_and(runs) {
                return false;
            }
            made_at(&schema["comment"])
                .or_else(|| seen.get(&seen_key(server, name)).copied())
                .is_some_and(|made| now_ms.saturating_sub(made) >= IDLE_MS)
        })
        .count();
    u64::try_from(count).unwrap_or(u64::MAX)
}

pub(super) fn read_seen(path: &Path) -> BTreeMap<String, i64> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<BTreeMap<String, Value>>(&t).ok())
        .map(|m| {
            m.into_iter()
                .filter_map(|(k, v)| v.as_i64().map(|at| (k, at)))
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn write_seen(path: &Path, seen: &BTreeMap<String, i64>) -> Result<(), String> {
    let text = serde_json::to_string(seen).map_err(|e| e.to_string())?;
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, text).map_err(|e| format!("{}: {e}", partial.display()))?;
    std::fs::rename(&partial, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{leaked, made_at, pid_of, update_seen, url_from_file};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn test_schema_pid_leak_and_url_file_permissions_matrix() {
        assert_eq!(pid_of("spawn_test_42_abc"), Some(42));
        assert_eq!(pid_of("public"), None);
        let mut seen = BTreeMap::new();
        assert!(update_seen(
            &mut seen,
            "srv",
            &["spawn_test_999999_old"],
            1_000
        ));
        assert_eq!(made_at(&json!(r#"{"made_at_ms":1000}"#)), Some(1_000));
        let rows = vec![
            json!({"name": "spawn_test_999999_old", "comment": r#"{"made_at_ms":1000}"#, "held": false}),
        ];
        let count = leaked(&rows, "srv", &seen, 1_000 + 25 * 3_600_000, &|_| false);
        assert_eq!(count, 1);

        let dir = std::env::temp_dir().join(format!("spawn-sch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("test.url");
        std::fs::write(&f, "postgres://u:p@127.0.0.1:5432/spawn_test\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let uid = rustix::process::getuid().as_raw();
        assert!(url_from_file(&f, Some("postgres://u:p@127.0.0.1:5432/spawn_live"), uid).is_ok());
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(url_from_file(&f, None, uid).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

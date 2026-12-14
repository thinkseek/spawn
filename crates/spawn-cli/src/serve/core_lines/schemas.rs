//! Leaked test schemas (objective 094): the schemas of the test databases
//! that are the leftovers of a test that is gone.
//!
//! A schema (not `public`, not the system's) is leaked only when all three
//! hold:
//! - no live session holds it: no session's `application_name` is its name
//!   (a test's store names its session after its schema,
//!   `PostgresStore::connect_in_schema_with_options`);
//! - its owner's pid is gone: the `<pid>` of `spawn_test_<pid>_...` is no
//!   process on this host (a pid that runs counts as alive: in a gate's PID
//!   namespace that can only under-count); a name with no pid has no owner;
//! - it has been idle 24 h: made at least 24 h ago by its comment
//!   `{"made_at_ms": <ms>}`, or, with no comment or one that does not read
//!   so, first seen at least 24 h ago by this reader, which keeps its first
//!   sights in `<root>/test-schemas-seen.json` (`{"<server>/<schema>": <first
//!   seen ms>}`): a schema is added when first seen, a first sight never
//!   moves, and a schema no longer there is dropped (a server that did not
//!   answer keeps its entries).
//!
//! The test servers: the env's `SPAWN_TEST_DATABASE_URL` ("test") and
//! `SPAWN_FLEET_TEST_DATABASE_URL` ("fleet_test"), then the Core lines
//! file's `storage.test_database_url_files` [{name, url_file}]. Agents can
//! write that file, so a URL file is used only when this user owns it as a
//! regular file at mode 0600, its URL names a local socket or a loopback
//! host, and it does not name the live database (`SPAWN_DATABASE_URL`),
//! compared by the database each names, never by text ([`url_from_file`]).
//! No URL is ever printed.
//!
//! Read only: nothing here drops, alters or comments on a schema.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// How long a schema must have been idle to be a leftover.
const IDLE_MS: i64 = 86_400_000;

/// The seen file's name under the workspace root.
/// (The workspaces' size leaves it out, `crate::storage::workspaces`.)
pub(super) const SEEN_FILE: &str = crate::storage::TEST_SCHEMAS_SEEN;

/// One `storage.test_database_url_files` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UrlFile {
    pub(super) name: String,
    pub(super) path: PathBuf,
}

/// The URL in the file at `path`, or why it is refused: not a regular file
/// this user (`uid`) owns at mode 0600, not a postgres URL, a host that is
/// not this one's (a socket or loopback), or the live database (`live`,
/// compared by the database each names using `defaults`). The reason never
/// holds the URL.
pub(super) fn url_from_file_with(
    path: &Path,
    live: Option<&str>,
    uid: u32,
    defaults: &spawn_postgres::LibpqDefaults,
) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot be read: {}", error.kind()))?;
    if !metadata.file_type().is_file() {
        return Err("not a regular file".to_string());
    }
    if metadata.uid() != uid {
        return Err("not owned by this user".to_string());
    }
    let mode = metadata.mode() & 0o7777;
    if mode != 0o600 {
        return Err(format!("mode {mode:04o}, not 0600"));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot be read: {}", error.kind()))?;
    let url = text.trim().to_string();
    let named = spawn_postgres::database_identity_with_defaults(&url, defaults)?;
    if !named.is_local() {
        return Err("names a host that is not this one's (a local socket or loopback)".to_string());
    }
    if let Some(live) =
        live.and_then(|live| spawn_postgres::database_identity_with_defaults(live, defaults).ok())
        && live == named
    {
        return Err("names the live database".to_string());
    }
    Ok(url)
}

#[cfg(test)]
pub(super) fn url_from_file(path: &Path, live: Option<&str>, uid: u32) -> Result<String, String> {
    url_from_file_with(path, live, uid, &spawn_postgres::LibpqDefaults::default())
}

/// The `<pid>` of a test schema's name, `spawn_test_<pid>_...`; `None` for
/// a name with no pid.
pub(super) fn pid_of(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("spawn_test_")?;
    let digits = rest.split('_').next()?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// When a schema was made by its comment, `{"made_at_ms": <ms>}`; `None`
/// with no comment or one that does not read so.
pub(super) fn made_at(comment: &Value) -> Option<i64> {
    let text = comment.as_str()?;
    let value: Value = serde_json::from_str(text).ok()?;
    value["made_at_ms"].as_i64()
}

/// Whether process `pid` is on this host.
pub(super) fn pid_runs(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// The seen map's key of `schema` on `server`.
fn seen_key(server: &str, schema: &str) -> String {
    format!("{server}/{schema}")
}

/// Bring `seen` up to `server`'s schemas `names` at `now_ms`: a schema first
/// seen now is added, a first sight never moves, and a schema of this server
/// no longer there is dropped. Returns whether anything changed.
pub(super) fn update_seen(
    seen: &mut BTreeMap<String, i64>,
    server: &str,
    names: &[&str],
    now_ms: i64,
) -> bool {
    let prefix = format!("{server}/");
    let present: std::collections::BTreeSet<String> =
        names.iter().map(|name| seen_key(server, name)).collect();
    let before = seen.len();
    seen.retain(|key, _| !key.starts_with(&prefix) || present.contains(key));
    let mut changed = seen.len() != before;
    for key in present {
        if let std::collections::btree_map::Entry::Vacant(slot) = seen.entry(key) {
            slot.insert(now_ms);
            changed = true;
        }
    }
    changed
}

/// How many of `server`'s `schemas` (`[{name, comment, held}]`, as
/// `spawn_postgres::test_schemas_with_passfile` gives them) are leaked at `now_ms`: not
/// held, their pid gone (`runs`), idle 24 h by their comment or else by
/// their first sight in `seen`.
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
            if schema["held"].as_bool() != Some(false) {
                return false;
            }
            if pid_of(name).is_some_and(runs) {
                return false;
            }
            let made =
                made_at(&schema["comment"]).or_else(|| seen.get(&seen_key(server, name)).copied());
            made.is_some_and(|made| now_ms.saturating_sub(made) >= IDLE_MS)
        })
        .count();
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// The seen file's map: empty when there is none or it does not read.
pub(super) fn read_seen(path: &Path) -> BTreeMap<String, i64> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, Value>>(&text).ok())
        .map(|map| {
            map.into_iter()
                .filter_map(|(key, value)| value.as_i64().map(|at| (key, at)))
                .collect()
        })
        .unwrap_or_default()
}

/// Write the seen map to `path`, through a file beside it renamed over it.
pub(super) fn write_seen(path: &Path, seen: &BTreeMap<String, i64>) -> Result<(), String> {
    let text = serde_json::to_string(seen).map_err(|error| error.to_string())?;
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, text).map_err(|error| format!("{}: {error}", partial.display()))?;
    std::fs::rename(&partial, path).map_err(|error| format!("{}: {error}", path.display()))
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

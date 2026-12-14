//! Libpq `.pgpass` password lookup and effective-user resolution for PostgreSQL URLs.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::SecretString;

/// Resolve libpq passfile path from `PGPASSFILE` (if non-empty) else `$HOME/.pgpass`.
#[must_use]
pub fn resolve_passfile_path(pgpassfile: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(path) = pgpassfile.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    home.filter(|value| !value.is_empty())
        .map(|home_dir| Path::new(home_dir).join(".pgpass"))
}

const DEFAULT_PORT: u16 = 5432;
const DEFAULT_SOCKET_DIRS: [&str; 3] = ["/tmp", "/var/run/postgresql", "/run/postgresql"];
static REFUSED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

#[derive(Debug)]
pub(crate) enum PassfileConfigError {
    InvalidUrl(postgres::Error),
    PassfileRead { path: PathBuf, reason: String },
}

impl std::fmt::Display for PassfileConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(error) => write!(formatter, "{error}"),
            Self::PassfileRead { path, reason } => {
                write!(formatter, "invalid passfile {}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for PassfileConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidUrl(error) => Some(error),
            Self::PassfileRead { .. } => None,
        }
    }
}

fn resolve_effective_user(config: &postgres::Config, default_user: Option<&str>) -> Option<String> {
    config
        .get_user()
        .filter(|v| !v.is_empty())
        .or_else(|| default_user.filter(|v| !v.is_empty()))
        .map(str::to_string)
        .or_else(|| whoami::username().ok().filter(|v| !v.is_empty()))
}

pub(crate) fn config(
    url: &str,
    passfile: Option<&Path>,
) -> Result<postgres::Config, PassfileConfigError> {
    config_with_default_user(url, passfile, None)
}

pub(crate) fn config_with_default_user(
    url: &str,
    passfile: Option<&Path>,
    default_user: Option<&str>,
) -> Result<postgres::Config, PassfileConfigError> {
    let mut config: postgres::Config = url.parse().map_err(PassfileConfigError::InvalidUrl)?;
    let resolved_user = resolve_effective_user(&config, default_user);
    if config.get_user().is_none()
        && let Some(user) = resolved_user.as_deref()
    {
        config.user(user);
    }
    if config.get_password().is_none()
        && let Some(path) = passfile
    {
        fill_from(&mut config, path, resolved_user.as_deref())?;
    }
    Ok(config)
}

fn fill_from(
    config: &mut postgres::Config,
    path: &Path,
    default_user: Option<&str>,
) -> Result<(), PassfileConfigError> {
    if let Some(password) = lookup(path, &Target::of(config, default_user))? {
        config.password(password.expose_secret());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    host: String,
    default_socket: bool,
    port: String,
    database: Option<String>,
    user: Option<String>,
}

impl Target {
    fn of(config: &postgres::Config, fallback_user: Option<&str>) -> Self {
        let (host, socket) = match config.get_hosts().first() {
            Some(postgres::config::Host::Tcp(name)) => (name.clone(), false),
            Some(postgres::config::Host::Unix(path)) => (path.display().to_string(), true),
            None => match config.get_hostaddrs().first() {
                Some(ip) => (ip.to_string(), false),
                None => (String::from("localhost"), true),
            },
        };
        let default_socket = socket
            && (host == "localhost"
                || DEFAULT_SOCKET_DIRS
                    .iter()
                    .any(|dir| Path::new(&host) == Path::new(dir)));
        let user = config
            .get_user()
            .or_else(|| fallback_user.filter(|v| !v.is_empty()))
            .map(str::to_string);
        let database = config
            .get_dbname()
            .map(str::to_string)
            .or_else(|| user.clone());
        Self {
            host,
            default_socket,
            port: config
                .get_ports()
                .first()
                .copied()
                .unwrap_or(DEFAULT_PORT)
                .to_string(),
            database,
            user,
        }
    }
}

fn lookup(path: &Path, target: &Target) -> Result<Option<SecretString>, PassfileConfigError> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PassfileConfigError::PassfileRead {
                path: path.to_path_buf(),
                reason: error.to_string(),
            });
        }
    };
    if !meta.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            refused(path);
            return Ok(None);
        }
    }
    let raw = std::fs::read_to_string(path).map_err(|error| PassfileConfigError::PassfileRead {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })?;
    let text = SecretString::new(raw);
    Ok(password_in(text.expose_secret(), target))
}

fn refused(path: &Path) {
    let mut said = REFUSED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if said.insert(path.to_path_buf()) {
        eprintln!(
            "spawn: passfile {} has group or world access; not used (chmod 600)",
            path.display()
        );
    }
}

fn password_in(text: &str, target: &Target) -> Option<SecretString> {
    text.lines().find_map(|line| {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with('#') || line.is_empty() {
            return None;
        }
        let fields = fields(line);
        let [host, port, database, user, password] = fields.as_slice() else {
            return None;
        };
        let host_matches = matches_opt(host, Some(&target.host))
            || (target.default_socket && host.text.expose_secret() == "localhost" && !host.escaped);
        (host_matches
            && matches_opt(port, Some(&target.port))
            && matches_opt(database, target.database.as_deref())
            && matches_opt(user, target.user.as_deref()))
        .then(|| password.text.clone())
    })
}

#[derive(Debug, Clone)]
struct Field {
    text: SecretString,
    escaped: bool,
}

impl Field {
    fn from_raw(raw: String, escaped: bool) -> Self {
        Self {
            text: SecretString::new(raw),
            escaped,
        }
    }
}

fn matches_opt(field: &Field, value: Option<&str>) -> bool {
    let text = field.text.expose_secret();
    (text == "*" && !field.escaped) || value == Some(text)
}

fn fields(line: &str) -> Vec<Field> {
    let (mut fields, mut current, mut escaped) = (Vec::new(), String::new(), false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    escaped = true;
                }
            }
            ':' if fields.len() < 4 => {
                fields.push(Field::from_raw(std::mem::take(&mut current), escaped));
                escaped = false;
            }
            c => current.push(c),
        }
    }
    fields.push(Field::from_raw(current, escaped));
    fields
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::{Target, config_with_default_user, fields, fill_from, lookup, password_in};

    fn target(host: &str, socket: bool) -> Target {
        Target {
            host: host.into(),
            default_socket: socket,
            port: "5432".into(),
            database: Some("spawn".into()),
            user: Some("ckl".into()),
        }
    }

    fn pw(text: &str, t: &Target) -> Option<String> {
        password_in(text, t).map(|s| s.expose_secret().to_string())
    }

    fn temp_file(tag: &str, bytes: &[u8], mode: u32) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "spawn-passfile-{tag}-{}-{nanos:x}",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        path
    }

    fn escaped(value: &str) -> String {
        value.replace('\\', "\\\\").replace(':', "\\:")
    }

    #[test]
    fn the_first_matching_line_wins_past_comments_and_other_users() {
        let text = "# a comment\nhost:5432:spawn:other:nope\nhost:5432:spawn:ckl:first\nhost:5432:spawn:ckl:second\n";
        assert_eq!(pw(text, &target("host", false)).as_deref(), Some("first"));
        assert_eq!(pw(text, &target("elsewhere", false)), None);
    }

    #[test]
    fn a_star_matches_anything_and_an_escaped_star_only_a_star() {
        let tcp = target("db.example", false);
        assert_eq!(pw("*:*:*:*:pw", &tcp).as_deref(), Some("pw"));
        assert!(password_in("\\*:*:*:*:pw", &tcp).is_none());
        assert_eq!(
            pw("*:5433:*:*:pw\n*:5432:spawn:*:here", &tcp).as_deref(),
            Some("here")
        );
    }

    #[test]
    fn escapes_stand_for_a_colon_and_a_backslash() {
        assert_eq!(
            pw("*:*:*:*:a\\:b\\\\c", &target("h", false)).as_deref(),
            Some("a:b\\c")
        );
        assert_eq!(
            pw("h\\:x:*:*:*:pw", &target("h:x", false)).as_deref(),
            Some("pw")
        );
        let parsed = fields("a:b:c:d:e:secret_tail");
        assert_eq!(parsed.len(), 5);
        assert!(!format!("{parsed:?}").contains("secret_tail"));
        assert_eq!(
            pw("*:*:*:*:e:f", &target("h", false)).as_deref(),
            Some("e:f")
        );
    }

    #[test]
    fn localhost_matches_a_default_socket_and_a_path_its_own_socket() {
        let socket = target("/var/run/postgresql", true);
        assert_eq!(
            pw("localhost:5432:spawn:ckl:pw", &socket).as_deref(),
            Some("pw")
        );
        assert_eq!(
            pw("/var/run/postgresql:5432:spawn:ckl:pw", &socket).as_deref(),
            Some("pw")
        );
        assert!(password_in("localhost:5432:spawn:ckl:pw", &target("/srv/sock", false)).is_none());
        assert!(password_in("localhost:5432:spawn:ckl:pw", &target("127.0.0.1", false)).is_none());
    }

    #[test]
    fn a_short_line_is_no_match() {
        assert!(password_in("host:5432:spawn", &target("host", false)).is_none());
    }

    #[test]
    fn a_file_others_can_read_is_not_used_and_a_private_one_is() {
        let path = temp_file("perm", b"*:*:*:*:pw\n", 0o644);
        let refused = lookup(&path, &target("h", false)).expect("0644 returns Ok(None)");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let used = lookup(&path, &target("h", false)).expect("valid passfile");
        let missing = lookup(&path.with_extension("none"), &target("h", false)).expect("missing");
        let _ = std::fs::remove_file(&path);
        assert!(refused.is_none() && missing.is_none());
        assert_eq!(
            used.as_ref().map(crate::SecretString::expose_secret),
            Some("pw")
        );
    }

    #[test]
    fn undecodable_mode_0600_passfile_returns_typed_read_error() {
        let path = temp_file("badutf8", &[0xff_u8, 0xfe, b'\n'], 0o600);
        assert!(matches!(
            lookup(&path, &target("h", false)),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        assert!(matches!(
            super::config("postgres://u@h/db", Some(&path)),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_target_is_the_urls_first_host_port_database_and_user() {
        let got = Target::of(
            &"postgres://ckl@db.example:6000/spawn"
                .parse()
                .expect("parse"),
            None,
        );
        assert_eq!(
            (got.host.as_str(), got.default_socket, got.port.as_str()),
            ("db.example", false, "6000")
        );
        assert_eq!(
            (got.database.as_deref(), got.user.as_deref()),
            (Some("spawn"), Some("ckl"))
        );
        let got = Target::of(
            &"host=/var/run/postgresql user=ckl".parse().expect("parse"),
            None,
        );
        assert!(got.default_socket && got.port == "5432" && got.database.as_deref() == Some("ckl"));
    }

    #[test]
    fn url_without_user_resolves_explicit_default_or_os_user_in_config() {
        let target_no_user =
            Target::of(&"postgres://db.example/spawn".parse().expect("parse"), None);
        assert_eq!(
            (
                target_no_user.user.as_deref(),
                target_no_user.database.as_deref()
            ),
            (None, Some("spawn"))
        );
        assert!(password_in("db.example:5432:spawn::empty_user_pw", &target_no_user).is_none());
        assert_eq!(
            pw("db.example:5432:spawn:*:wildcard_pw", &target_no_user).as_deref(),
            Some("wildcard_pw")
        );

        let url_neither: postgres::Config = "host=db.example".parse().expect("parse");
        let target_neither = Target::of(&url_neither, None);
        assert_eq!(
            (
                target_neither.user.as_deref(),
                target_neither.database.as_deref()
            ),
            (None, None)
        );
        assert!(password_in("db.example:5432:::empty_pw", &target_neither).is_none());
        let with_explicit = Target::of(&url_neither, Some("alice"));
        assert_eq!(
            (
                with_explicit.user.as_deref(),
                with_explicit.database.as_deref()
            ),
            (Some("alice"), Some("alice"))
        );

        let path = temp_file(
            "explicit",
            b"db.example:5432:alice:alice:explicit_user_pw\n",
            0o600,
        );
        assert_eq!(
            super::config("postgres://db.example/alice", Some(&path))
                .expect("parse")
                .get_password(),
            None
        );
        let explicit =
            config_with_default_user("host=db.example", Some(&path), Some("alice")).expect("parse");
        assert_eq!(
            (explicit.get_password(), explicit.get_user()),
            (Some(&b"explicit_user_pw"[..]), Some("alice"))
        );
        let expected_os_user = whoami::username().ok().filter(|v| !v.is_empty());
        assert_eq!(
            super::config("postgres://db.example/alice", None)
                .expect("parse")
                .get_user()
                .map(str::to_string),
            expected_os_user
        );
        let _ = std::fs::remove_file(&path);
    }

    struct TempScramEnv {
        admin: postgres::Client,
        temp_db: String,
        role_to_drop: Option<String>,
        dir: std::path::PathBuf,
    }
    impl Drop for TempScramEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            let _ = self.admin.batch_execute(&format!(
                "drop database if exists \"{}\" with (force)",
                self.temp_db
            ));
            if let Some(ref role) = self.role_to_drop {
                let ident = format!("\"{}\"", role.replace('"', "\"\""));
                let _ = self
                    .admin
                    .batch_execute(&format!("drop role if exists {ident}"));
            }
        }
    }

    fn current_db_user(store: &crate::PostgresStore) -> String {
        store
            .lock()
            .query_one("select current_user::text", &[])
            .expect("current_user")
            .get(0)
    }

    #[test]
    fn live_scram_connects_when_url_omits_username_via_mode_0600_passfile() {
        let Ok(url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
            return;
        };
        let os_user = whoami::username().expect("process username");
        let full: postgres::Config = url.parse().expect("parse test url");
        let host = match full.get_hosts().first() {
            Some(postgres::config::Host::Tcp(h)) => h.clone(),
            Some(postgres::config::Host::Unix(p)) => p.display().to_string(),
            None => "localhost".to_string(),
        };
        let port = full.get_ports().first().copied().unwrap_or(5432);
        let mut admin = postgres::Client::connect(&url, postgres::NoTls).expect("admin connect");
        let nonce = format!(
            "{}_{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let (temp_db, role_pw) = (
            format!("spawn_pgpass_nouser_{nonce}"),
            format!("pgpass_scram_pw_{nonce}"),
        );
        let role_exists: bool = admin
            .query_one(
                "select exists (select 1 from pg_roles where rolname = $1)",
                &[&os_user],
            )
            .expect("check role")
            .get(0);
        assert!(!role_exists || full.get_user() == Some(os_user.as_str()));
        let role_ident = format!("\"{}\"", os_user.replace('"', "\"\""));
        if !role_exists {
            admin
                .batch_execute(&format!(
                    "create role {role_ident} login password '{}'",
                    role_pw.replace('\'', "''")
                ))
                .expect("create role");
        }
        let pass_for_file = if role_exists {
            String::from_utf8_lossy(full.get_password().unwrap_or_default()).into_owned()
        } else {
            role_pw
        };
        admin
            .batch_execute(&format!("create database \"{temp_db}\" owner {role_ident}"))
            .expect("create temp db");
        let dir = std::env::temp_dir().join(format!("spawn-pgpass-nouser-{nonce}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let pf = dir.join("pgpass");
        let _cleanup = TempScramEnv {
            admin,
            temp_db: temp_db.clone(),
            role_to_drop: (!role_exists).then(|| os_user.clone()),
            dir,
        };
        std::fs::write(
            &pf,
            format!(
                "{}:{port}:{}:{}:{}\n",
                escaped(&host),
                escaped(&temp_db),
                escaped(&os_user),
                escaped(&pass_for_file)
            ),
        )
        .expect("write pgpass");
        std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let omitted_user_url = if host.starts_with('/') {
            format!("postgres://{}:{port}/{temp_db}", host.replace('/', "%2F"))
        } else {
            format!("postgres://{host}:{port}/{temp_db}")
        };
        let opts = crate::ConnectOptions {
            passfile: Some(pf),
            statement_timeout: None,
        };
        let store = crate::PostgresStore::connect_with_options(&omitted_user_url, &opts)
            .expect("connect via passfile");
        assert_eq!(current_db_user(&store), os_user);
        assert_eq!(
            current_db_user(&store.new_connection().expect("new_connection")),
            os_user
        );
        let _ = store
            .connector(std::time::Duration::from_secs(5))
            .connect()
            .expect("connector");
    }

    #[test]
    fn a_url_without_its_password_logs_in_with_the_passfiles() {
        let Ok(url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
            return;
        };
        let full: postgres::Config = url.parse().expect("parse");
        let Some(password) = full
            .get_password()
            .map(|b| String::from_utf8_lossy(b).into_owned())
        else {
            return;
        };
        let target = Target::of(&full, None);
        let (Some(database), Some(user)) = (target.database.as_deref(), target.user.as_deref())
        else {
            return;
        };
        let host = if target.default_socket {
            "localhost".to_string()
        } else {
            escaped(&target.host)
        };
        let line = format!(
            "# spawn's test\n*:*:*:someone_else:nope\n{host}:{}:{}:{}:{}\n",
            target.port,
            escaped(database),
            escaped(user),
            escaped(&password)
        );
        let path = temp_file("login", line.as_bytes(), 0o600);
        let mut without = postgres::Config::new();
        for h in full.get_hosts() {
            match h {
                postgres::config::Host::Tcp(n) => {
                    without.host(n);
                }
                postgres::config::Host::Unix(d) => {
                    without.host_path(d);
                }
            }
        }
        full.get_ports().iter().for_each(|&p| {
            without.port(p);
        });
        if let Some(u) = full.get_user() {
            without.user(u);
        }
        if let Some(d) = full.get_dbname() {
            without.dbname(d);
        }
        let before = without.get_password().is_none();
        fill_from(&mut without, &path, None).expect("fill_from");
        let filled = without.get_password() == full.get_password();
        let connected = without.connect(postgres::NoTls).is_ok();
        let _ = std::fs::remove_file(&path);
        assert!(before && filled && connected);
    }

    #[test]
    fn resolve_passfile_path_prefers_pgpassfile_then_home_pgpass() {
        use std::ffi::OsStr;
        use std::path::PathBuf;
        assert_eq!(
            super::resolve_passfile_path(
                Some(OsStr::new("/run/secrets/pgpass")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/run/secrets/pgpass"))
        );
        assert_eq!(
            super::resolve_passfile_path(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.pgpass"))
        );
        assert_eq!(
            super::resolve_passfile_path(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.pgpass"))
        );
        assert_eq!(
            super::resolve_passfile_path(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
        assert_eq!(super::resolve_passfile_path(None, None), None);
    }
}

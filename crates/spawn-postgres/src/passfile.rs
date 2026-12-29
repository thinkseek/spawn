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
    if config.get_password().is_none_or(<[u8]>::is_empty)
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

const PASSFILE_MAX_BYTES: u64 = 64 * 1024;

#[cfg(unix)]
fn reject_symlink_ancestors(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let mut prefix = PathBuf::new();
    for component in parent.components() {
        prefix.push(component.as_os_str());
        if matches!(
            component,
            std::path::Component::RootDir | std::path::Component::CurDir
        ) {
            continue;
        }
        if std::fs::symlink_metadata(&prefix)?.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("passfile parent {} is a symlink", prefix.display()),
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn effective_uid() -> std::io::Result<u32> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    parse_effective_uid(&status).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing effective Uid in /proc/self/status",
        )
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_effective_uid(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    })
}

fn open_passfile(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    reject_symlink_ancestors(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    options.open(path)
}

fn lookup(path: &Path, target: &Target) -> Result<Option<SecretString>, PassfileConfigError> {
    use std::io::Read as _;
    let fail = |reason: String| PassfileConfigError::PassfileRead {
        path: path.to_path_buf(),
        reason,
    };
    let file = match open_passfile(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(fail(error.to_string())),
    };
    let meta = file.metadata().map_err(|error| fail(error.to_string()))?;
    if !meta.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o400 && mode != 0o600 {
            refused(path);
            return Ok(None);
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let euid = effective_uid().map_err(|error| fail(error.to_string()))?;
        if meta.uid() != euid {
            return Err(fail(format!(
                "passfile owner uid {} does not match effective uid {euid}",
                meta.uid()
            )));
        }
    }
    let mut bytes = Vec::new();
    let mut reader = file.take(PASSFILE_MAX_BYTES + 1);
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| fail(error.to_string()))?;
    if bytes.len() as u64 > PASSFILE_MAX_BYTES {
        return Err(fail(format!("passfile exceeds {PASSFILE_MAX_BYTES} bytes")));
    }
    let raw = String::from_utf8(bytes).map_err(|error| fail(error.to_string()))?;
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

    #[test]
    fn passfile_rejects_symlink_fifo_loose_mode_and_oversize_and_accepts_0400_0600() {
        let t = target("h", false);
        let real = temp_file("real", b"*:*:*:*:pw\n", 0o600);
        let lookup_pw = |path: &std::path::Path| {
            lookup(path, &t).map(|found| found.map(|s| s.expose_secret().to_string()))
        };
        assert_eq!(lookup_pw(&real).expect("0600"), Some("pw".into()));
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o400)).expect("chmod");
        assert_eq!(lookup_pw(&real).expect("0400"), Some("pw".into()));
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        assert!(lookup_pw(&real).expect("0640 ignored").is_none());

        let link = real.with_extension("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert!(matches!(
            lookup(&link, &t),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);

        let fifo = temp_file("fifo", b"", 0o600);
        let _ = std::fs::remove_file(&fifo);
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        assert!(lookup_pw(&fifo).expect("fifo ignored").is_none());
        let _ = std::fs::remove_file(&fifo);

        let edge = temp_file("edge", &vec![b'#'; 64 * 1024], 0o600);
        assert!(lookup_pw(&edge).expect("64 KiB accepted").is_none());
        let _ = std::fs::remove_file(&edge);
        let big = temp_file("oversize", &vec![b'#'; 64 * 1024 + 1], 0o600);
        assert!(matches!(
            lookup(&big, &t),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        let _ = std::fs::remove_file(&big);
    }

    #[test]
    fn passfile_empty_url_password_symlink_parent_and_effective_uid_contract() {
        let ep = temp_file(
            "empty_pw",
            b"db.example:5432:alice:alice:from_pgpass\n",
            0o600,
        );
        for url in [
            "postgres://alice:@db.example/alice",
            "host=db.example user=alice dbname=alice password=''",
        ] {
            let cfg = super::config(url, Some(&ep)).expect("consult pgpass on empty password");
            assert_eq!(cfg.get_password(), Some(&b"from_pgpass"[..]), "{url}");
        }
        let explicit = super::config("postgres://alice:inline@db.example/alice", Some(&ep))
            .expect("preserve non-empty password");
        assert_eq!(explicit.get_password(), Some(&b"inline"[..]));
        let _ = std::fs::remove_file(&ep);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!(
            "spawn-passfile-anc-{}-{nanos:x}",
            std::process::id()
        ));
        let (real_dir, link_dir) = (base.join("real"), base.join("link"));
        std::fs::create_dir_all(&real_dir).expect("mkdir");
        let inside = real_dir.join(".pgpass");
        std::fs::write(&inside, b"*:*:*:*:pw\n").expect("write");
        std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("symlink dir");
        assert!(
            lookup(&inside, &target("h", false))
                .expect("real ancestor ok")
                .is_some()
        );
        assert!(matches!(
            lookup(&link_dir.join(".pgpass"), &target("h", false)),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(
            super::parse_effective_uid("Name:\tspawn\nUid:\t1000\t1001\t1001\t1001\nGid:\t1000\n"),
            Some(1001)
        );
        assert_eq!(super::parse_effective_uid("Name:\tspawn\n"), None);
        assert_eq!(super::parse_effective_uid("Uid:\t1000\n"), None);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt as _;
            let owned = temp_file("uid_ok", b"*:*:*:*:pw\n", 0o600);
            let euid = super::effective_uid().expect("linux effective_uid");
            assert_eq!(std::fs::metadata(&owned).expect("meta").uid(), euid);
            assert!(
                lookup(&owned, &target("h", false))
                    .expect("owned ok")
                    .is_some()
            );
            let _ = std::fs::remove_file(&owned);
        }
    }

    fn escaped(value: &str) -> String {
        value.replace('\\', "\\\\").replace(':', "\\:")
    }

    #[test]
    fn passfile_matching_escapes_permissions_targets_and_resolution_contract() {
        let text = "# a comment\nhost:5432:spawn:other:nope\nhost:5432:spawn:ckl:first\nhost:5432:spawn:ckl:second\n";
        assert_eq!(pw(text, &target("host", false)).as_deref(), Some("first"));
        assert_eq!(pw(text, &target("elsewhere", false)), None);

        let tcp = target("db.example", false);
        assert_eq!(pw("*:*:*:*:pw", &tcp).as_deref(), Some("pw"));
        assert!(password_in("\\*:*:*:*:pw", &tcp).is_none());
        assert_eq!(
            pw("*:5433:*:*:pw\n*:5432:spawn:*:here", &tcp).as_deref(),
            Some("here")
        );

        assert_eq!(
            pw("*:*:*:*:a\\:b\\\\c", &target("h", false)).as_deref(),
            Some("a:b\\c")
        );
        assert_eq!(
            pw("h\\:x:*:*:*:pw", &target("h:x", false)).as_deref(),
            Some("pw")
        );
        let parsed = fields("a:b:c:d:e:secret_tail");
        assert!(parsed.len() == 5 && !format!("{parsed:?}").contains("secret_tail"));
        assert_eq!(
            pw("*:*:*:*:e:f", &target("h", false)).as_deref(),
            Some("e:f")
        );

        let sock = target("/var/run/postgresql", true);
        assert_eq!(
            pw("localhost:5432:spawn:ckl:pw", &sock).as_deref(),
            Some("pw")
        );
        assert_eq!(
            pw("/var/run/postgresql:5432:spawn:ckl:pw", &sock).as_deref(),
            Some("pw")
        );
        assert!(password_in("localhost:5432:spawn:ckl:pw", &target("/srv/sock", false)).is_none());
        assert!(password_in("localhost:5432:spawn:ckl:pw", &target("127.0.0.1", false)).is_none());
        assert!(password_in("host:5432:spawn", &target("host", false)).is_none());

        let perm = temp_file("perm", b"*:*:*:*:pw\n", 0o644);
        let refused = lookup(&perm, &target("h", false)).expect("0644");
        std::fs::set_permissions(&perm, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let used = lookup(&perm, &target("h", false)).expect("0600");
        let missing = lookup(&perm.with_extension("none"), &target("h", false)).expect("missing");
        let _ = std::fs::remove_file(&perm);
        assert!(refused.is_none() && missing.is_none());
        assert_eq!(
            used.as_ref().map(crate::SecretString::expose_secret),
            Some("pw")
        );

        let bad = temp_file("badutf8", &[0xff_u8, 0xfe, b'\n'], 0o600);
        assert!(matches!(
            lookup(&bad, &target("h", false)),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        assert!(matches!(
            super::config("postgres://u@h/db", Some(&bad)),
            Err(super::PassfileConfigError::PassfileRead { .. })
        ));
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn passfile_targets_default_user_and_path_resolution_contract() {
        use std::ffi::OsStr;
        use std::path::PathBuf;
        let g1 = Target::of(
            &"postgres://ckl@db.example:6000/spawn".parse().unwrap(),
            None,
        );
        assert_eq!(
            (
                g1.host.as_str(),
                g1.default_socket,
                g1.port.as_str(),
                g1.database.as_deref(),
                g1.user.as_deref()
            ),
            ("db.example", false, "6000", Some("spawn"), Some("ckl"))
        );
        let g2 = Target::of(&"host=/var/run/postgresql user=ckl".parse().unwrap(), None);
        assert!(g2.default_socket && g2.port == "5432" && g2.database.as_deref() == Some("ckl"));

        let no_user = Target::of(&"postgres://db.example/spawn".parse().unwrap(), None);
        assert_eq!(
            (no_user.user.as_deref(), no_user.database.as_deref()),
            (None, Some("spawn"))
        );
        assert!(password_in("db.example:5432:spawn::empty_user_pw", &no_user).is_none());
        assert_eq!(
            pw("db.example:5432:spawn:*:wildcard_pw", &no_user).as_deref(),
            Some("wildcard_pw")
        );

        let neither_cfg: postgres::Config = "host=db.example".parse().unwrap();
        let neither = Target::of(&neither_cfg, None);
        assert_eq!(
            (neither.user.as_deref(), neither.database.as_deref()),
            (None, None)
        );
        assert!(password_in("db.example:5432:::empty_pw", &neither).is_none());
        let with_alice = Target::of(&neither_cfg, Some("alice"));
        assert_eq!(
            (with_alice.user.as_deref(), with_alice.database.as_deref()),
            (Some("alice"), Some("alice"))
        );

        let ep = temp_file(
            "explicit",
            b"db.example:5432:alice:alice:explicit_user_pw\n",
            0o600,
        );
        assert_eq!(
            super::config("postgres://db.example/alice", Some(&ep))
                .unwrap()
                .get_password(),
            None
        );
        let exp = config_with_default_user("host=db.example", Some(&ep), Some("alice")).unwrap();
        assert_eq!(
            (exp.get_password(), exp.get_user()),
            (Some(&b"explicit_user_pw"[..]), Some("alice"))
        );
        assert_eq!(
            super::config("postgres://db.example/alice", None)
                .unwrap()
                .get_user()
                .map(str::to_string),
            whoami::username().ok().filter(|v| !v.is_empty())
        );
        let _ = std::fs::remove_file(&ep);

        for (env_p, home, want) in [
            (
                Some("/run/secrets/pgpass"),
                Some("/home/u"),
                Some("/run/secrets/pgpass"),
            ),
            (Some(""), Some("/home/u"), Some("/home/u/.pgpass")),
            (None, Some("/home/u"), Some("/home/u/.pgpass")),
            (Some(""), Some(""), None),
            (None, None, None),
        ] {
            assert_eq!(
                super::resolve_passfile_path(env_p.map(OsStr::new), home.map(OsStr::new)),
                want.map(PathBuf::from)
            );
        }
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
}

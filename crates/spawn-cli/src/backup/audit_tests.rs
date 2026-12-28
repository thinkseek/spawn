//! Audit 49 regression tests: backup URL errors never leak credentials, and
//! backup R2 credentials are opened once with no-follow/exact-mode checks.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use super::{CRED_R2, parse_pg_url, resolve_backup_r2};
use crate::test_scratch::TestScratch;

fn write_mode(path: &Path, body: &str, mode: u32) {
    let _ = fs::remove_file(path);
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn parse_pg_url_errors_never_leak_connection_secrets() {
    let bad = "postgresql+psycopg://user:s3cret@db.example:5432/spawn";
    let err = parse_pg_url(bad).unwrap_err();
    assert_eq!(err, "not a postgres:// URL");
    for secret in ["s3cret", "user", "db.example", "spawn"] {
        assert!(!err.contains(secret), "{secret} leaked in {err}");
    }
    for other in ["mysql://user:s3cret@h/db", "s3cret"] {
        let err = parse_pg_url(other).unwrap_err();
        assert!(!err.contains("s3cret") && !err.contains("mysql"), "{err}");
    }
}

#[test]
fn backup_r2_credentials_refuse_symlinks_and_executable_modes() {
    let dir = TestScratch::new("backup", "audit-r2-cred");
    let (cred, home) = (dir.join("cred"), dir.join("home"));
    fs::create_dir_all(&cred).unwrap();
    fs::create_dir_all(&home).unwrap();
    let body = "SPAWN_R2_ENDPOINT=https://r2.example\nSPAWN_R2_BUCKET=spawn-store\nSPAWN_R2_ACCESS_KEY_ID=id1\nSPAWN_R2_SECRET_ACCESS_KEY=s3cret-r2\n";
    let target = cred.join("outside");
    write_mode(&target, body, 0o600);
    symlink(&target, cred.join(CRED_R2)).unwrap();
    let err = resolve_backup_r2(Some(&cred), None, &home, |_| None).unwrap_err();
    assert!(
        err.starts_with("credential r2.credentials")
            && err.contains("must be a regular file")
            && !err.contains("s3cret-r2"),
        "{err}"
    );
    fs::remove_file(cred.join(CRED_R2)).unwrap();
    for mode in [0o500, 0o700, 0o640] {
        write_mode(&cred.join(CRED_R2), body, mode);
        let err = resolve_backup_r2(Some(&cred), None, &home, |_| None).unwrap_err();
        assert!(
            err.starts_with("credential r2.credentials")
                && err.contains("must be 0400 or 0600")
                && !err.contains("s3cret-r2"),
            "{err}"
        );
    }
    for mode in [0o400, 0o600] {
        write_mode(&cred.join(CRED_R2), body, mode);
        let r2 = resolve_backup_r2(Some(&cred), None, &home, |_| None).unwrap();
        assert_eq!(
            (
                r2.access_key.as_str(),
                r2.secret_key.as_str(),
                r2.bucket.as_str()
            ),
            ("id1", "s3cret-r2", "spawn-store")
        );
    }
}

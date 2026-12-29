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

#[test]
fn backup_credentials_refuse_oversized_key_and_env_files() {
    let dir = TestScratch::new("backup", "audit-credential-cap");
    let (cred, home) = (dir.join("cred"), dir.join("home"));
    fs::create_dir_all(&cred).unwrap();
    fs::create_dir_all(&home).unwrap();
    let huge = format!(
        "SPAWN_R2_ENDPOINT=https://r2.example\nSPAWN_R2_BUCKET=spawn-store\nSPAWN_R2_ACCESS_KEY_ID=id1\nSPAWN_R2_SECRET_ACCESS_KEY=s3cret-r2\n{}",
        "#".repeat(crate::config::MAX_CREDENTIAL_BYTES)
    );
    write_mode(&cred.join(CRED_R2), &huge, 0o600);
    let err = resolve_backup_r2(Some(&cred), None, &home, |_| None).unwrap_err();
    assert!(
        err.contains("exceeds") && !err.contains("s3cret-r2"),
        "{err}"
    );
    fs::remove_file(cred.join(CRED_R2)).unwrap();
    let env_file = home.join("r2.env");
    write_mode(&env_file, &huge, 0o600);
    let err = resolve_backup_r2(None, Some(env_file.clone()), &home, |_| None).unwrap_err();
    assert!(
        err.contains("exceeds") && !err.contains("s3cret-r2"),
        "{err}"
    );
    let key = home.join("backup.key.k1");
    write_mode(
        &key,
        &"k".repeat(crate::config::MAX_CREDENTIAL_BYTES + 1),
        0o600,
    );
    let err = super::private_file(&key, "the backup key").unwrap_err();
    assert!(err.contains("exceeds"), "{err}");
}

#[test]
fn gpg_uses_the_validated_key_fd_and_rejects_symlinked_keys() {
    use super::{Key, decrypt_with, encrypt_with};
    let dir = TestScratch::new("backup", "audit-gpg-fd");
    let key_file = dir.join("backup.key.k1");
    write_mode(&key_file, "made-up-gpg-passphrase-0123456789", 0o600);
    let key = Key {
        name: "k1".into(),
        file: key_file.clone(),
    };
    let raw = dir.join("raw.bin");
    let encrypted = dir.join("raw.gpg");
    let back = dir.join("back.bin");
    fs::write(&raw, b"payload for gpg passphrase fd").unwrap();
    if std::process::Command::new("gpg")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    encrypt_with(&key, &raw, &encrypted).expect("encrypt via passphrase fd");
    decrypt_with(&key, &encrypted, &back).expect("decrypt via passphrase fd");
    assert_eq!(fs::read(&back).unwrap(), fs::read(&raw).unwrap());
    let link = dir.join("link.key");
    symlink(&key_file, &link).unwrap();
    let linked = Key {
        name: "k1".into(),
        file: link,
    };
    let err = encrypt_with(&linked, &raw, &dir.join("linked.gpg")).unwrap_err();
    assert!(err.contains("link.key"), "{err}");
}

#[test]
fn stamp_parse_skips_non_ascii_byte_boundaries_without_panicking() {
    assert_eq!(super::Stamp::parse("éééééééé"), None);
    assert_eq!(
        super::Stamp::parse("ééé20260102-030405éé").map(|s| s.text()),
        Some("20260102-030405".to_string())
    );
}

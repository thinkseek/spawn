//! Regression tests for fd-safe credential loading: symlinks are refused and
//! modes outside 0400/0600 (including 0500/0700) are rejected without leaking.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use crate::config::{load_credential_file, load_credential_secret, open_credential_file};
use crate::config_file::SecretString;
use crate::test_scratch::TestScratch;

fn write_mode(path: &Path, body: &str, mode: u32) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn credential_loading_refuses_symlinks_and_non_private_modes() {
    let dir = TestScratch::new("config", "audit-credential-fd");
    let canary = "credential-canary-value-4901";
    let real = dir.join("real.secret");
    write_mode(&real, &format!("{canary}\n"), 0o600);

    let link = dir.join("sym.cred");
    symlink(&real, &link).unwrap();
    let err = load_credential_secret(Some(&dir), "sym.cred").unwrap_err();
    assert!(
        err.contains("must be a regular file") && !err.contains(canary),
        "{err}"
    );
    assert!(load_credential_file(Some(&dir), "sym.cred").is_err());
    assert!(open_credential_file(Some(&dir), "sym.cred").is_err());

    for mode in [0o500, 0o700, 0o640, 0o444] {
        let name = format!("mode-{mode:o}.cred");
        let path = dir.join(&name);
        write_mode(&path, &format!("{canary}\n"), mode);
        let err = load_credential_secret(Some(&dir), &name).unwrap_err();
        assert!(
            err.starts_with("credential ")
                && err.contains("must be 0400 or 0600")
                && !err.contains(canary),
            "{err}"
        );
        assert!(load_credential_file(Some(&dir), &name).is_err());
        assert!(open_credential_file(Some(&dir), &name).is_err());
    }

    for mode in [0o400, 0o600] {
        let name = format!("ok-{mode:o}.cred");
        let path = dir.join(&name);
        write_mode(&path, &format!("{canary}\n"), mode);
        let (opened_path, mut file) = open_credential_file(Some(&dir), &name)
            .unwrap()
            .expect("credential");
        assert_eq!(opened_path, path);
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(text, format!("{canary}\n"));
        assert_eq!(
            load_credential_secret(Some(&dir), &name)
                .unwrap()
                .map(SecretString::into_inner),
            Some(canary.to_string())
        );
        assert_eq!(load_credential_file(Some(&dir), &name).unwrap(), Some(path));
    }

    let subdir = dir.join("a-directory");
    std::fs::create_dir_all(&subdir).unwrap();
    assert!(
        load_credential_secret(Some(&dir), "a-directory")
            .unwrap_err()
            .contains("must be a regular file")
    );
}

#[test]
fn oversized_credentials_are_rejected_before_reading() {
    let dir = TestScratch::new("config", "audit-credential-cap");
    let name = "oversized.cred";
    let body = "x".repeat(crate::config::MAX_CREDENTIAL_BYTES + 1);
    write_mode(&dir.join(name), &body, 0o600);
    let err = load_credential_secret(Some(&dir), name).unwrap_err();
    assert!(err.contains("exceeds"), "{err}");
    let err = open_credential_file(Some(&dir), name).unwrap_err();
    assert!(err.contains("exceeds"), "{err}");
    let boundary = "x".repeat(crate::config::MAX_CREDENTIAL_BYTES);
    write_mode(&dir.join("max.cred"), &boundary, 0o600);
    assert!(load_credential_secret(Some(&dir), "max.cred").is_ok());
}

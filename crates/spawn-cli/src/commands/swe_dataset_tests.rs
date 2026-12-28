use super::*;
use crate::test_scratch::TestScratch;
use std::os::unix::fs::symlink;

#[test]
fn audit60_write_dataset_creates_private_files_and_dir() {
    let sc = TestScratch::new("swe", "audit60-private");
    let out = sc.path().join("out/deep");
    write_dataset(&out, &[json!({"a": 1})], &json!({"ok": true})).unwrap();
    assert_eq!(
        fs::symlink_metadata(&out).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for name in ["swe-trajectories.jsonl", "swe-summary.json"] {
        let path = out.join(name);
        assert_eq!(
            fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        fs::read_to_string(out.join("swe-trajectories.jsonl")).unwrap(),
        "{\"a\":1}\n"
    );
    assert!(
        fs::read_to_string(out.join("swe-summary.json"))
            .unwrap()
            .contains("\"ok\": true")
    );
}

#[test]
fn audit60_write_dataset_refuses_symlinked_dir_and_file() {
    let sc = TestScratch::new("swe", "audit60-symlink");
    let real = sc.path().join("real");
    fs::create_dir_all(&real).unwrap();
    let link = sc.path().join("link");
    symlink(&real, &link).unwrap();
    assert!(write_dataset(&link, &[], &json!({})).is_err());
    assert!(!real.join("swe-trajectories.jsonl").exists());

    let out = sc.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let victim = sc.path().join("victim");
    fs::write(&victim, "keep").unwrap();
    symlink(&victim, out.join("swe-trajectories.jsonl")).unwrap();
    assert!(write_dataset(&out, &[], &json!({})).is_err());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
}

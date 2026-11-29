#![cfg(test)]
//! Flag parsing: bounds, conflicts and retired flags.

use super::parse_args;

#[test]
fn cli_flag_parsing_validates_bounds_and_conflicts() {
    let ok = parse_args(&[
        "--apply".into(),
        "--json".into(),
        "--rsi-dir".into(),
        "/tmp/rsi-gc".into(),
        "--keep-releases".into(),
        "2".into(),
        "--queue-retention-days".into(),
        "1".into(),
        "--jobs-retention-days".into(),
        "1".into(),
        "--artifact-retention-days".into(),
        "1".into(),
    ])
    .expect("valid flags");
    assert!(ok.apply);
    assert!(ok.json);
    assert_eq!(ok.keep_releases, 2);

    assert!(parse_args(&["--db-only".into(), "--disk-only".into()]).is_err());
    assert!(
        parse_args(&[
            "--keep-releases".into(),
            "1".into(),
            "--rsi-dir".into(),
            "/tmp/x".into(),
        ])
        .is_err()
    );
    assert!(
        parse_args(&[
            "--stale-exec-secs".into(),
            "300".into(),
            "--rsi-dir".into(),
            "/tmp/x".into(),
        ])
        .is_err(),
        "retired --stale-exec-secs flag must be rejected"
    );
    assert!(
        parse_args(&[
            "--artifact-retention-days".into(),
            "0".into(),
            "--rsi-dir".into(),
            "/tmp/x".into(),
        ])
        .is_err()
    );
    assert!(parse_args(&["--rsi-dir".into(), "relative/path".into()]).is_err());
}

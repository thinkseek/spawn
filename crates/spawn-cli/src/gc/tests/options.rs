#![cfg(test)]
//! Flag parsing: bounds, conflicts and retired flags, and the host sweep's
//! scopes and flags.

use std::path::PathBuf;
use std::time::Duration;

use super::{GcScope, TEST_TTLS, parse_args};

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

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

#[test]
fn host_scopes_take_their_flags_with_defaults_and_refuse_conflicts() {
    let host = parse_args(&words("--host --rsi-dir /tmp/rsi-gc")).expect("--host");
    let GcScope::Host(flags) = host.scope else {
        panic!("--host is the host scope: {:?}", host.scope);
    };
    assert_eq!(flags.ttl, TEST_TTLS, "60 minutes, 24 hours, 7 days");
    assert_eq!(
        (flags.ram_root, flags.tmp_root, flags.worktree_root),
        (None, None, None)
    );
    assert!(!host.apply, "a dry run unless --apply");

    let all = parse_args(&words(
        "--all --apply --rsi-dir /tmp/rsi-gc --ram-root /dev/shm --ram-ttl-minutes 5 \
         --tmp-root /tmp --tmp-ttl-hours 2 --worktree-root /w --target-ttl-days 3",
    ))
    .expect("--all with every host flag");
    assert!(all.apply);
    let GcScope::All(flags) = all.scope else {
        panic!("--all is the all scope: {:?}", all.scope);
    };
    assert_eq!(flags.ram_root, Some(PathBuf::from("/dev/shm")));
    assert_eq!(flags.tmp_root, Some(PathBuf::from("/tmp")));
    assert_eq!(flags.worktree_root, Some(PathBuf::from("/w")));
    assert_eq!(flags.ttl.ram, Duration::from_mins(5));
    assert_eq!(flags.ttl.tmp, Duration::from_hours(2));
    assert_eq!(flags.ttl.target, Duration::from_hours(3 * 24));

    let standard = parse_args(&words("--dry-run --rsi-dir /tmp/rsi-gc")).expect("--dry-run");
    assert_eq!(standard.scope, GcScope::Standard);
    for refused in [
        "--host --all",
        "--host --db-only",
        "--disk-only --all",
        "--dry-run --apply",
        "--ram-root /dev/shm",
        "--db-only --worktree-root /w",
        "--host --ram-ttl-minutes 0",
        "--host --tmp-ttl-hours 8761",
        "--host --ram-root relative/dir",
        "--host --target-ttl-days x",
    ] {
        let given = format!("{refused} --rsi-dir /tmp/rsi-gc");
        assert!(
            parse_args(&words(&given)).is_err(),
            "{refused} must be refused"
        );
    }
}

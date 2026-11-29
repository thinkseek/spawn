#![cfg(test)]

//! The values records are built from refuse what their types do not allow,
//! at construction and at parse alike.

use std::collections::BTreeSet;

use super::samples::{path, paths};
use crate::coord::{CoordError, NonEmpty, REPO_PATH_CAP, Replan, RepoPath, Sha256, Text};

#[test]
fn text_is_one_to_n_bytes_without_control_characters_but_newline_and_tab() {
    assert!(Text::<4>::new("abcd").is_ok());
    assert!(Text::<4>::new("a\nb\tc").is_err(), "five bytes");
    assert!(Text::<5>::new("a\nb\tc").is_ok());
    assert_eq!(
        Text::<4>::new(""),
        Err(CoordError::Invalid {
            what: "text",
            reason: "empty",
        })
    );
    assert_eq!(
        Text::<4>::new("abcde"),
        Err(CoordError::TooLarge {
            what: "text",
            len: 5,
            cap: 4,
        })
    );
    assert!(Text::<4>::new("\u{e9}\u{e9}").is_ok(), "bytes, not chars");
    assert!(Text::<3>::new("\u{e9}\u{e9}").is_err(), "four bytes");
    for control in ["\0", "\r", "\u{1b}[2J", "\u{7f}", "\u{85}"] {
        assert!(
            Text::<64>::new(format!("a{control}b")).is_err(),
            "{control:?}"
        );
    }
    let parsed: Result<Text<4>, _> = serde_json::from_str(r#""abcde""#);
    assert!(parsed.is_err());
    let parsed: Result<Text<4>, _> = serde_json::from_str(r#""a\u0000""#);
    assert!(parsed.is_err());
    let parsed: Text<4> = serde_json::from_str(r#""ab""#).expect("parse");
    assert_eq!(parsed.as_str(), "ab");
}

#[test]
fn non_empty_refuses_empty_lists_and_sets() {
    assert!(NonEmpty::new(Vec::<u8>::new()).is_err());
    assert!(NonEmpty::new(BTreeSet::<u8>::new()).is_err());
    let list = NonEmpty::new(vec![2, 1, 2]).expect("non-empty");
    assert_eq!(list.len(), 3, "a list keeps order and repeats");
    let set = NonEmpty::new(BTreeSet::from([2, 1, 2])).expect("non-empty");
    assert_eq!(set.iter().copied().collect::<Vec<_>>(), [1, 2]);
    assert_eq!(set.into_inner(), BTreeSet::from([1, 2]));
    let parsed: Result<NonEmpty<Vec<u8>>, _> = serde_json::from_str("[]");
    assert!(parsed.is_err());
    let parsed: NonEmpty<BTreeSet<u8>> = serde_json::from_str("[3,1]").expect("parse");
    assert_eq!(serde_json::to_string(&parsed).expect("serialize"), "[1,3]");
}

#[test]
fn repo_paths_are_relative_real_names_only() {
    for good in [
        "a",
        "a/b.rs",
        "docs/feature-map/registry.json",
        "a b/c d",
        "...",
        "..a",
        "a..",
        ".gitignore",
        ".github/workflows/ci.yml",
        "web/src/\u{e9}t\u{e9}.ts",
    ] {
        assert_eq!(path(good).as_str(), good);
    }
    for bad in [
        "",
        "/etc/passwd",
        "a/",
        "a//b",
        ".",
        "..",
        "./a",
        "a/./b",
        "../outside",
        "a/../../outside",
        "a/..",
        ".git",
        "a/.git/config",
        ".GIT",
        ".git.",
        ".git ",
        "a\nb",
        "a\0b",
        "a\rb",
        "a\tb",
        "a\u{7f}b",
    ] {
        assert!(
            matches!(RepoPath::new(bad), Err(CoordError::Invalid { .. })),
            "{bad:?}"
        );
        let json = serde_json::to_string(bad).expect("quote");
        assert!(serde_json::from_str::<RepoPath>(&json).is_err(), "{bad:?}");
    }
    assert!(RepoPath::new("a".repeat(REPO_PATH_CAP)).is_ok());
    assert!(matches!(
        RepoPath::new("a".repeat(REPO_PATH_CAP + 1)),
        Err(CoordError::TooLarge { .. })
    ));
}

#[test]
fn within_is_component_wise() {
    assert!(path("a/b").is_within(&path("a/b")));
    assert!(path("a/b/c").is_within(&path("a/b")));
    assert!(path("a/b/c").is_within(&path("a")));
    assert!(!path("a/bc").is_within(&path("a/b")));
    assert!(!path("a").is_within(&path("a/b")));
    assert!(!path("b/a").is_within(&path("a")));
}

#[test]
fn nesting_is_within_either_way() {
    for (a, b) in [("a", "a"), ("a", "a/b"), ("a/b", "a/b/c/d")] {
        assert!(path(a).nests_with(&path(b)), "{a} {b}");
        assert!(path(b).nests_with(&path(a)), "{b} {a}");
    }
    for (a, b) in [("a/b", "a/bc"), ("a/b", "a/c"), ("ab", "a"), ("a/b", "b")] {
        assert!(!path(a).nests_with(&path(b)), "{a} {b}");
        assert!(!path(b).nests_with(&path(a)), "{b} {a}");
    }
}

#[test]
fn a_replan_names_conflicts_only_among_its_paths() {
    let replan = Replan::new(paths(&["a", "b"]), paths(&["b"])).expect("subset");
    assert_eq!(replan.paths(), &paths(&["a", "b"]));
    assert_eq!(replan.conflicts(), &paths(&["b"]));
    assert!(Replan::new(paths(&["a"]), paths(&["a"])).is_ok());
    for conflicts in [&["c"][..], &["a", "c"], &["a/b"]] {
        assert!(
            matches!(
                Replan::new(paths(&["a", "b"]), paths(conflicts)),
                Err(CoordError::Invalid { what: "replan", .. })
            ),
            "{conflicts:?}"
        );
    }
}

#[test]
fn digests_are_sha256_prefixed_lowercase_hex_like_spawn_cas() {
    let empty = Sha256::of(b"");
    let text = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    assert_eq!(empty.to_string(), text);
    assert_eq!(text.parse::<Sha256>(), Ok(empty));
    assert_eq!(
        serde_json::to_string(&empty).expect("serialize"),
        format!("\"{text}\"")
    );
    let parsed: Sha256 = serde_json::from_str(&format!("\"{text}\"")).expect("parse");
    assert_eq!(parsed, empty);
    assert_eq!(empty.as_bytes()[..2], [0xe3, 0xb0]);
    let hex = &text["sha256:".len()..];
    for bad in [
        hex.to_string(),
        format!("sha256:{}", &hex[1..]),
        format!("sha256:{hex}0"),
        format!("sha256:{}", hex.to_uppercase()),
        format!("SHA256:{hex}"),
        format!("sha1:{hex}"),
        format!("blake3:{hex}"),
        format!("sha256: {}", &hex[1..]),
        format!("sha256:{}g", &hex[1..]),
    ] {
        assert!(bad.parse::<Sha256>().is_err(), "{bad}");
    }
}

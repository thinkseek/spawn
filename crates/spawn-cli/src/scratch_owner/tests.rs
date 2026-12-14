use std::path::{Path, PathBuf};

use serde_json::json;

use super::{Claim, OWNER_FILE, Parsed, build_path_ok, change, claim, claim_in};

const HOUR_MS: i64 = 3_600_000;

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let root = crate::storage::tests::scratch(tag);
        std::fs::create_dir_all(&root).unwrap();
        Self(std::fs::canonicalize(&root).unwrap())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn claimed(dir: &Path, words: &[&str], now: i64) -> Result<Claim, String> {
    let owned: Vec<String> = words.iter().map(ToString::to_string).collect();
    claim(dir, &Parsed::of(&owned).unwrap(), now)
}

#[test]
fn claim_schema_and_build_path_validation_contract() {
    let sample = Claim {
        agent: "rev-e.96_x".into(),
        objective: "4/140".into(),
        created_ms: 1_000,
        lease_until_ms: 1_000 + 24 * HOUR_MS,
        build: vec!["target".into(), "a/b/target".into()],
    };
    let line = sample.line();
    assert!(
        !line.contains('\n')
            && Claim::parse(&line) == Some(sample.clone())
            && Claim::parse(&format!("{line}\n")) == Some(sample.clone())
    );
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "agent",
            "build",
            "created_ms",
            "lease_until_ms",
            "objective"
        ]
    );
    for (field, bad) in [
        ("extra", json!(1)),
        ("agent", json!("")),
        ("agent", json!("a b")),
        ("agent", json!("x".repeat(65))),
        ("objective", json!("4/14")),
        ("objective", json!("0/140")),
        ("build", json!(["src"])),
        ("created_ms", json!("1")),
    ] {
        let mut changed = value.clone();
        changed[field] = bad;
        assert_eq!(Claim::parse(&changed.to_string()), None, "{field}");
    }
    let mut without = value;
    without.as_object_mut().unwrap().remove("build");
    assert_eq!(
        (
            Claim::parse(&without.to_string()),
            Claim::parse("4242 123456"),
            sample.pair()
        ),
        (None, None, Some((4, 140)))
    );

    for good in ["target", "t/target", "a/b-c/target"] {
        assert!(build_path_ok(good), "{good}");
    }
    for bad in [
        "",
        "t",
        "target/x",
        "/abs/target",
        "../target",
        "a/../target",
        "./target",
        "a//target",
        "targets",
    ] {
        assert!(!build_path_ok(bad), "{bad}");
    }
}

#[test]
fn claim_refusal_lease_lifecycle_symlink_safety_and_gone_contract() {
    let sc = Scratch::new("claim-all");
    let (dir, outside) = (sc.0.join("c"), sc.0.join("outside"));
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::create_dir_all(outside.join("target")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
    std::fs::write(dir.join("file"), "x").unwrap();
    std::os::unix::fs::symlink(&dir, sc.0.join("alias")).unwrap();
    let base = ["--agent", "rev-e", "--objective", "1/7"];
    for (target, more, holds) in [
        (PathBuf::from("relative/c"), &[][..], "absolute"),
        (sc.0.join("alias"), &[], "a symlink"),
        (dir.clone(), &["--build", "link/target"], "a symlink"),
        (dir.clone(), &["--build", "file/target"], "not a directory"),
        (dir.clone(), &["--build", "t"], "ending in target"),
        (dir.clone(), &["--lease-hours", "0"], "--lease-hours"),
        (dir.clone(), &["--lease-hours", "169"], "--lease-hours"),
    ] {
        let words: Vec<&str> = base.iter().chain(more).copied().collect();
        assert!(claimed(&target, &words, 5).unwrap_err().contains(holds));
    }
    assert!(std::fs::symlink_metadata(dir.join(OWNER_FILE)).is_err());
    std::fs::write(dir.join(OWNER_FILE), "4242 123456\n").unwrap();
    assert!(
        claimed(&dir, &base, 5)
            .unwrap_err()
            .contains("does not hold a claim")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(OWNER_FILE)).unwrap(),
        "4242 123456\n"
    );

    // Claim, renew, release, takeover, no temp leftovers.
    let a = sc.0.join("a");
    std::fs::create_dir_all(&a).unwrap();
    let now = 1_000_000;
    let made = claimed(
        &a,
        &[
            "--agent",
            "rev-e",
            "--objective",
            "1/7",
            "--build",
            "t/target",
            "--build",
            "base/target",
        ],
        now,
    )
    .unwrap();
    assert_eq!(
        (
            made.objective.as_str(),
            made.lease_until_ms,
            made.build.as_slice()
        ),
        (
            "1/007",
            now + 24 * HOUR_MS,
            &["t/target".into(), "base/target".into()][..]
        )
    );
    assert_eq!(claim_in(&a), Some(made.clone()));
    assert_eq!(
        std::fs::read_to_string(a.join(OWNER_FILE)).unwrap(),
        format!("{}\n", made.line())
    );
    assert!(
        claimed(&a, &["--agent", "rev-b", "--objective", "1/8"], now + 1)
            .unwrap_err()
            .contains("renew or release")
    );
    let renewed = change(&a, |c| c.lease_until_ms = now + 5 * HOUR_MS).unwrap();
    assert_eq!(
        (renewed.created_ms, claim_in(&a).map(|c| c.lease_until_ms)),
        (now, Some(now + 5 * HOUR_MS))
    );
    change(&a, |c| c.lease_until_ms = now + 2).unwrap();
    assert_eq!(
        claimed(&a, &["--agent", "rev-b", "--objective", "1/8"], now + 3)
            .unwrap()
            .agent,
        "rev-b"
    );
    let unclaimed = sc.0.join("bare");
    std::fs::create_dir_all(&unclaimed).unwrap();
    assert!(change(&unclaimed, |_| {}).unwrap_err().contains("no claim"));
    assert_eq!(
        std::fs::read_dir(&a)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect::<Vec<_>>(),
        [OWNER_FILE]
    );
}

#[test]
fn owner_temp_symlink_safety_and_gone_detection_contract() {
    let sc = Scratch::new("claim-gone");
    // Temp file symlink is never followed.
    let td = sc.0.join("tmp-guard");
    std::fs::create_dir_all(&td).unwrap();
    let elsewhere = sc.0.join("elsewhere");
    std::fs::write(&elsewhere, "kept").unwrap();
    let tmp = td.join(format!("{OWNER_FILE}.{}.tmp", std::process::id()));
    std::os::unix::fs::symlink(&elsewhere, &tmp).unwrap();
    assert!(claimed(&td, &["--agent", "a", "--objective", "4/145"], 1_000).is_err());
    assert!(
        std::fs::read_to_string(&elsewhere).unwrap() == "kept" && !td.join(OWNER_FILE).exists()
    );
    std::fs::remove_file(&tmp).unwrap();
    assert!(claimed(&td, &["--agent", "a", "--objective", "4/145"], 1_000).is_ok());

    // Gone detection.
    let g = sc.0.join("g");
    std::fs::create_dir_all(&g).unwrap();
    claimed(&g, &["--agent", "a", "--objective", "4/220"], 1_000).unwrap();
    std::fs::remove_dir_all(&g).unwrap();
    assert!(super::gone(&g) && super::gone(&sc.0.join("p/q")));
    assert!(
        change(&g, |c| c.lease_until_ms = 0)
            .unwrap_err()
            .contains("No such file")
    );
    std::fs::create_dir_all(sc.0.join("real")).unwrap();
    std::os::unix::fs::symlink(sc.0.join("real"), sc.0.join("link")).unwrap();
    std::fs::write(sc.0.join("plain"), "x").unwrap();
    for not_gone in [
        PathBuf::from("relative/g"),
        sc.0.join("x").join("..").join("g"),
        PathBuf::from(format!("{}/./g", sc.0.display())),
        sc.0.clone(),
        sc.0.join("link/g"),
        sc.0.join("plain/g"),
    ] {
        assert!(!super::gone(&not_gone), "{}", not_gone.display());
    }
}

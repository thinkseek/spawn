#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use spawn_cas::GitOid;
use spawn_host::workspace::DynRefLedger;
use spawn_host::{
    BorderRefTarget, CasMerkleStore, D6StoreError, InMemoryRefLedger, LedgerSnapshot, RefLedger,
};

use super::tests::{Scratch, git};
use super::{Artifacts, Fallback, Primary, PrimaryRequest, PrimarySettings, Published, Spool};

#[derive(Default)]
struct HookLedger {
    inner: InMemoryRefLedger,
    fail_oid: bool,
    oid_lookups: AtomicUsize,
}

impl RefLedger for HookLedger {
    spawn_host::delegate_ref_ledger!(
        inner;
        record_snapshot, get_snapshot, cas_ref, land_main_ref, list_refs
    );

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.oid_lookups.fetch_add(1, Ordering::SeqCst);
        if self.fail_oid {
            return Err(D6StoreError::Ledger(
                "synthetic snapshot lookup outage".to_string(),
            ));
        }
        self.inner.get_snapshot_by_oid(git_oid)
    }
}

struct Fixture {
    dir: Scratch,
    seed: PathBuf,
    repo: PathBuf,
    base: String,
    cas: Arc<CasMerkleStore>,
    ledger: DynRefLedger,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        Self::with_ledger(tag, Arc::new(InMemoryRefLedger::new()))
    }

    fn with_ledger(tag: &str, ledger: DynRefLedger) -> Self {
        let dir = Scratch::new(tag);
        let seed = dir.0.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(seed.join("a.txt"), b"base\n").unwrap();
        git(&seed, &["add", "a.txt"]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        let repo = dir.0.join("mirror.git");
        let out = spawn_host::test_git_command()
            .args(["clone", "-q", "--bare"])
            .arg(&seed)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "bare clone: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let cas = Arc::new(CasMerkleStore::open(dir.0.join("cas")).unwrap());
        Self {
            dir,
            seed,
            repo,
            base,
            cas,
            ledger,
        }
    }

    fn add_commit(&self, file: &str, content: &str, message: &str, push: bool) -> String {
        std::fs::write(self.seed.join(file), content).unwrap();
        git(&self.seed, &["add", file]);
        git(&self.seed, &["commit", "-q", "-m", message]);
        let oid = git(&self.seed, &["rev-parse", "HEAD"]);
        if push {
            git(
                &self.seed,
                &["push", "-q", self.repo.to_str().unwrap(), "main"],
            );
        }
        oid
    }

    fn add_candidate(&self) -> String {
        self.add_commit("b.txt", "candidate\n", "candidate", true)
    }

    fn five_commit_chain(&self, prefix: &str) -> Vec<String> {
        let mut oids = vec![self.base.clone()];
        for step in 1..=4 {
            oids.push(self.add_commit(
                &format!("{prefix}-chain-{step}.txt"),
                &format!("{prefix} chain {step}\n"),
                &format!("{prefix} chain {step}"),
                true,
            ));
        }
        oids
    }

    fn import_d6(&self, repo: &Path) {
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                self.cas.as_ref(),
                self.ledger.as_ref(),
                "remote-d6-fallback",
                repo,
                "test import",
            )
            .unwrap();
    }

    fn publish_at(
        &self,
        root: &Path,
        repo: &Path,
        base: &str,
        candidate: &str,
    ) -> Result<(Option<Published>, Published), String> {
        let primary = Primary::new(
            PrimarySettings {
                fallback: Fallback::FallbackLocal,
                believe_reject: false,
                spool: Spool::Shared {
                    artifacts: root.join("artifacts"),
                    results: root.join("results"),
                },
                cargo_home: root.join("cargo"),
                queue_wait: Duration::from_secs(1),
                every: Duration::from_millis(10),
                limit: Duration::from_mins(1),
            },
            root.join("work"),
        );
        let request = PrimaryRequest {
            task: None,
            whose: "d6 fallback test".to_string(),
            priority: None,
            prefix: "gate",
            judging_id: None,
            repo,
            base,
            candidate,
            scenarios: repo,
            scenario: None,
            gate_env: &[],
            test_database: false,
            d6_border: Some((self.cas.clone(), self.ledger.clone())),
            required_labels: &[],
        };
        primary.publish_bundles(&request, &|| false)
    }

    fn publish(
        &self,
        repo: &Path,
        base: &str,
        candidate: &str,
    ) -> Result<(Option<Published>, Published), String> {
        self.publish_at(&self.dir.0, repo, base, candidate)
    }

    fn make_unsafe_mirrors(&self) -> (PathBuf, PathBuf) {
        let sym = self.dir.0.join("symlink-mirror.git");
        std::os::unix::fs::symlink(&self.repo, &sym).unwrap();
        let alt = self.dir.0.join("alternates-mirror.git");
        std::fs::create_dir_all(&alt).unwrap();
        git(&alt, &["init", "-q", "--bare"]);
        std::fs::write(
            alt.join("objects/info/alternates"),
            format!("{}/objects\n", self.repo.display()),
        )
        .unwrap();
        (sym, alt)
    }
}

fn fetch_bundle(check: &Path, bundle: &Path, reference: &str) {
    git(
        check,
        &[
            "fetch",
            "-q",
            bundle.to_str().unwrap(),
            &format!("{reference}:{reference}"),
        ],
    );
}

fn assert_baseline(root: &Path, base: &str, baseline: &Published) -> PathBuf {
    let check = root.join("check.git");
    std::fs::create_dir_all(&check).unwrap();
    git(&check, &["init", "-q", "--bare"]);
    let path = Artifacts::new(root.join("artifacts")).path_of(&baseline.digest);
    fetch_bundle(&check, &path, "refs/gate/base");
    assert_eq!(git(&check, &["rev-parse", "refs/gate/base"]), base);
    check
}

fn assert_delta_on_base(
    root: &Path,
    base: &str,
    candidate: &str,
    delta: Option<Published>,
    baseline: &Published,
) -> PathBuf {
    let delta = delta.expect("different base and candidate need a delta");
    let check = assert_baseline(root, base, baseline);
    let path = Artifacts::new(root.join("artifacts")).path_of(&delta.digest);
    git(&check, &["bundle", "verify", "-q", path.to_str().unwrap()]);
    fetch_bundle(&check, &path, "refs/gate/candidate");
    assert_eq!(
        git(&check, &["rev-parse", "refs/gate/candidate"]),
        candidate
    );
    git(&check, &["merge-base", "--is-ancestor", base, candidate]);
    check
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    spawn_host::test_git_command()
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn collect_named_files(root: &Path, name: &str, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|found| found == name) {
            out.push(path.clone());
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_named_files(&path, name, out);
        }
    }
}

#[cfg(unix)]
fn install_logging_fake_git(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let logger_dir = dir.join("git-probe-logger");
    std::fs::create_dir_all(&logger_dir).expect("git logger dir");
    let (log, wrapper) = (logger_dir.join("git-calls.log"), logger_dir.join("git"));
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 0\n",
            log.display()
        ),
    )
    .expect("write fake git");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake git");
    crate::sources::set_test_git_bin(Some(wrapper));
    log
}

fn assert_delta_count(
    root: &Path,
    base: &str,
    candidate: &str,
    delta: Option<Published>,
    baseline: &Published,
    expected_count: Option<&str>,
) {
    let check = assert_delta_on_base(root, base, candidate, delta, baseline);
    if let Some(count) = expected_count {
        assert_eq!(
            git(
                &check,
                &[
                    "rev-list",
                    "--count",
                    &format!("{base}..refs/gate/candidate")
                ]
            ),
            count
        );
    }
}

#[test]
fn d6_fallback_and_fail_closed_matrix() {
    for (tag, import_base, import_cand, use_missing_repo) in [
        ("d6-fallback-a", true, false, false),
        ("d6-fallback-b", false, false, false),
        ("d6-fallback-c", false, true, true),
    ] {
        let f = Fixture::new(tag);
        if import_base {
            f.import_d6(&f.repo);
        }
        let cand = f.add_candidate();
        if import_cand {
            f.import_d6(&f.repo);
        }
        let missing_repo = f.dir.0.join("no-bare-mirror.git");
        let repo = if use_missing_repo {
            assert!(!missing_repo.exists());
            &missing_repo
        } else {
            &f.repo
        };
        let (delta, base) = f.publish(repo, &f.base, &cand).unwrap();
        assert_delta_count(&f.dir.0, &f.base, &cand, delta, &base, None);
    }

    let eq = Fixture::new("d6-fallback-d");
    let (delta, base) = eq.publish(&eq.repo, &eq.base, &eq.base).unwrap();
    assert!(delta.is_none(), "equal commits have no delta");
    assert_baseline(&eq.dir.0, &eq.base, &base);

    let miss = Fixture::new("d6-fallback-e");
    miss.import_d6(&miss.repo);
    let missing_oid = "9".repeat(40);
    let err = miss
        .publish(&miss.repo, &miss.base, &missing_oid)
        .unwrap_err();
    assert!(
        err.contains(&format!("commit {missing_oid} missing from D6 RefLedger")),
        "{err}"
    );

    let bad_hex = miss
        .publish(&miss.repo, "not-a-commit", &"2".repeat(40))
        .unwrap_err();
    assert!(
        bad_hex.contains("invalid commit \"not-a-commit\""),
        "{bad_hex}"
    );

    let outage = Arc::new(HookLedger {
        fail_oid: true,
        ..Default::default()
    });
    let f_outage = Fixture::with_ledger("d6-fallback-f", outage);
    let cand = f_outage.add_candidate();
    let err = f_outage
        .publish(&f_outage.repo, &f_outage.base, &cand)
        .unwrap_err();
    assert!(
        err.contains("ledger lookup") && err.contains("synthetic snapshot lookup outage"),
        "{err}"
    );

    let counting = Arc::new(HookLedger::default());
    let f_count = Fixture::with_ledger("d6-fallback-i", counting.clone());
    f_count.import_d6(&f_count.repo);
    counting.oid_lookups.store(0, Ordering::SeqCst);
    let cand = f_count.add_candidate();
    let (delta, base) = f_count
        .publish(&f_count.repo, &f_count.base, &cand)
        .unwrap();
    assert_delta_count(&f_count.dir.0, &f_count.base, &cand, delta, &base, None);
    assert_eq!(counting.oid_lookups.load(Ordering::SeqCst), 2);
}

#[test]
fn d6_chain_alternates_and_lagging_mirror_export() {
    let f = Fixture::new("d6-fallback-jk");
    let oids = f.five_commit_chain("jk");
    let (base, cand) = (&oids[1], &oids[4]);
    f.import_d6(&f.repo);
    let (delta, baseline) = f.publish(&f.repo, base, cand).unwrap();
    assert_delta_count(&f.dir.0, base, cand, delta, &baseline, Some("3"));

    let (base_oid, cand_oid) = (
        GitOid::parse_hex(base).unwrap(),
        GitOid::parse_hex(cand).unwrap(),
    );
    let base_snap = f.ledger.get_snapshot_by_oid(&base_oid).unwrap().unwrap();
    let cand_snap = f.ledger.get_snapshot_by_oid(&cand_oid).unwrap().unwrap();
    let scratch = f.dir.0.join("alt-scratch-k");
    std::fs::create_dir_all(scratch.join("objects/info")).unwrap();
    git(&scratch, &["init", "-q", "--bare"]);
    let git_dir = git(
        &f.repo,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    );
    std::fs::write(
        scratch.join("objects/info/alternates"),
        format!("{}\n", PathBuf::from(git_dir).join("objects").display()),
    )
    .unwrap();
    let report = spawn_host::GitBorderAdapter::new()
        .export_refs(
            f.cas.as_ref(),
            Some(f.ledger.as_ref()),
            &scratch,
            &[
                BorderRefTarget {
                    git_ref: "refs/gate/base".to_string(),
                    snapshot: base_snap.id,
                },
                BorderRefTarget {
                    git_ref: "refs/gate/candidate".to_string(),
                    snapshot: cand_snap.id,
                },
            ],
        )
        .expect("alternates export");
    assert_eq!(report.snapshots_exported, 0);
    assert_eq!(report.refs["refs/gate/base"], base_oid);
    assert_eq!(report.refs["refs/gate/candidate"], cand_oid);

    let fl = Fixture::new("d6-fallback-l");
    let c1 = fl.add_commit("l-chain-1.txt", "l chain 1\n", "l chain 1", true);
    let base_l = fl.add_commit("l-chain-2.txt", "l chain 2\n", "l chain 2", true);
    let _c3 = fl.add_commit("l-chain-3.txt", "l chain 3\n", "l chain 3", false);
    let cand_l = fl.add_commit("l-chain-4.txt", "l chain 4\n", "l chain 4", false);
    assert_eq!(git(&fl.repo, &["rev-parse", "refs/heads/main"]), base_l);
    assert_eq!(c1.len(), 40);
    let d6source = fl.dir.0.join("d6source.git");
    git(
        &fl.dir.0,
        &[
            "clone",
            "-q",
            "--bare",
            fl.seed.to_str().unwrap(),
            d6source.to_str().unwrap(),
        ],
    );
    fl.import_d6(&d6source);
    let (delta, baseline) = fl.publish(&fl.repo, &base_l, &cand_l).unwrap();
    assert_delta_count(&fl.dir.0, &base_l, &cand_l, delta, &baseline, Some("2"));
}

#[test]
fn d6_shallow_and_truncated_mirrors_fall_back_to_cas_only() {
    let f = Fixture::new("d6-fallback-n");
    let oids = f.five_commit_chain("n");
    let (base, cand) = (&oids[2], &oids[4]);
    let shallow = f.dir.0.join("shallow-mirror.git");
    let clone = spawn_host::test_git_command()
        .args(["clone", "-q", "--bare", "--depth=3"])
        .arg(format!("file://{}", f.repo.display()))
        .arg(shallow.to_str().unwrap())
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "shallow clone: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    let marker = std::fs::read_to_string(shallow.join("shallow")).expect("shallow marker");
    assert!(marker.lines().any(|l| l.trim() == base), "{marker:?}");
    let c1_spec = format!("{}^{{commit}}", oids[1]);
    assert!(!git_ok(&shallow, &["cat-file", "-e", &c1_spec]));

    f.import_d6(&f.repo);
    let (delta, baseline) = f.publish(&shallow, base, cand).unwrap();
    assert_delta_count(&f.dir.0, base, cand, delta, &baseline, Some("2"));

    let root2 = f.dir.0.join("phase2");
    std::fs::create_dir_all(&root2).unwrap();
    let truncated = root2.join("truncated-mirror.git");
    std::fs::rename(&shallow, &truncated).unwrap();
    std::fs::remove_file(truncated.join("shallow")).unwrap();
    assert!(!truncated.join("shallow").exists());
    assert!(!git_ok(&truncated, &["cat-file", "-e", &c1_spec]));
    let (delta2, base2) = f.publish_at(&root2, &truncated, base, cand).unwrap();
    assert_delta_count(&root2, base, cand, delta2, &base2, Some("2"));

    let sym = f.dir.0.join("unsafe-symlink.git");
    std::os::unix::fs::symlink(&f.repo, &sym).unwrap();
    let err = f.publish(&sym, base, cand).unwrap_err();
    assert!(
        err.contains("unsafe bare mirror") && !err.contains("missing from D6 RefLedger"),
        "{err}"
    );
}

#[test]
fn d6_unsafe_mirrors_newline_and_dangling_parent_symlink_fail_closed() {
    let fh = Fixture::new("d6-fallback-h");
    fh.import_d6(&fh.repo);
    let cand_h = fh.add_candidate();
    let (sym_h, alt_h) = fh.make_unsafe_mirrors();
    #[cfg(unix)]
    let git_log = install_logging_fake_git(&fh.dir.0);
    for repo in [&sym_h, &alt_h] {
        let err = fh.publish(repo, &fh.base, &cand_h).unwrap_err();
        assert!(
            err.contains("missing from D6 RefLedger") && err.contains("unsafe bare mirror"),
            "{err}"
        );
    }
    #[cfg(unix)]
    {
        crate::sources::set_test_git_bin(None);
        let logged = std::fs::read_to_string(&git_log).unwrap_or_default();
        assert!(
            logged.trim().is_empty(),
            "observed fake-git calls:\n{logged}"
        );
    }

    let fm = Fixture::new("d6-fallback-mop");
    let cand = fm.add_candidate();
    fm.import_d6(&fm.repo);
    let weird = fm.dir.0.join("mirror\nwith-newline.git");
    std::fs::create_dir_all(&weird).unwrap();
    git(&weird, &["init", "-q", "--bare"]);
    assert!(weird.join("HEAD").is_file());
    let err = fm.publish(&weird, &fm.base, &cand).unwrap_err();
    assert!(
        err.contains("unsafe bare mirror")
            && err.contains("cannot be represented safely in Git alternates"),
        "{err}"
    );
    let mut alts = Vec::new();
    collect_named_files(&fm.dir.0, "alternates", &mut alts);
    assert!(alts.is_empty(), "{alts:?}");

    let (sym, alt) = fm.make_unsafe_mirrors();
    for repo in [&sym, &alt] {
        let err = fm.publish(repo, &fm.base, &cand).unwrap_err();
        assert!(
            err.contains("unsafe bare mirror") && !err.contains("missing from D6 RefLedger"),
            "{err}"
        );
    }

    let project = fm.dir.0.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::os::unix::fs::symlink(
        fm.dir.0.join("missing-sources-target"),
        project.join(".sources"),
    )
    .unwrap();
    let mirror = project.join(".sources/mirror.git");
    assert!(matches!(
        std::fs::symlink_metadata(&mirror),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(
        std::fs::symlink_metadata(project.join(".sources"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let err = fm.publish(&mirror, &fm.base, &cand).unwrap_err();
    assert!(err.contains("unsafe bare mirror"), "{err}");
}

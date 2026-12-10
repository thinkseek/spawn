#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use spawn_cas::{Digest, GitOid};
use spawn_host::workspace::DynRefLedger;
use spawn_host::{
    BorderRefTarget, CasMerkleStore, D6RefKind, D6StoreError, InMemoryRefLedger, LedgerRef,
    LedgerSnapshot, RefLedger,
};

use super::tests::{Scratch, git};
use super::{Artifacts, Fallback, Primary, PrimaryRequest, PrimarySettings, Published, Spool};

struct GitFixture {
    seed: PathBuf,
    repo: PathBuf,
    base: String,
}

impl GitFixture {
    fn new(root: &Path) -> Self {
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(seed.join("a.txt"), b"base\n").unwrap();
        git(&seed, &["add", "a.txt"]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);

        let repo = root.join("mirror.git");
        let output = spawn_host::test_git_command()
            .args(["clone", "-q", "--bare"])
            .arg(&seed)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "bare clone: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self { seed, repo, base }
    }

    fn add_candidate(&self) -> String {
        std::fs::write(self.seed.join("b.txt"), b"candidate\n").unwrap();
        git(&self.seed, &["add", "b.txt"]);
        git(&self.seed, &["commit", "-q", "-m", "candidate"]);
        let candidate = git(&self.seed, &["rev-parse", "HEAD"]);
        git(
            &self.seed,
            &["push", "-q", self.repo.to_str().unwrap(), "main"],
        );
        candidate
    }

    /// Add one more linear commit to the seed work repository, optionally
    /// advancing the bare mirror. Returns the new commit's 40-hex OID.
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
}

fn cas(root: &Path) -> Arc<CasMerkleStore> {
    Arc::new(CasMerkleStore::open(root.join("cas")).unwrap())
}

fn memory_ledger() -> DynRefLedger {
    Arc::new(InMemoryRefLedger::new())
}

fn import_into_d6(repo: &Path, cas: &CasMerkleStore, ledger: &dyn RefLedger) {
    spawn_host::GitBorderAdapter::new()
        .import_bare_repo(cas, ledger, "remote-d6-fallback", repo, "test import")
        .unwrap();
}

fn publish(
    root: &Path,
    repo: &Path,
    base: &str,
    candidate: &str,
    cas: Arc<CasMerkleStore>,
    ledger: DynRefLedger,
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
        d6_border: Some((cas, ledger)),
        required_labels: &[],
    };
    primary.publish_bundles(&request, &|| false)
}

fn artifact_path(root: &Path, published: &Published) -> PathBuf {
    Artifacts::new(root.join("artifacts")).path_of(&published.digest)
}

fn check_repository(root: &Path) -> PathBuf {
    let check = root.join("check.git");
    std::fs::create_dir_all(&check).unwrap();
    git(&check, &["init", "-q", "--bare"]);
    check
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

fn assert_baseline(root: &Path, base: &str, baseline: &Published) {
    let check = check_repository(root);
    let path = artifact_path(root, baseline);
    fetch_bundle(&check, &path, "refs/gate/base");
    assert_eq!(
        git(&check, &["rev-parse", "refs/gate/base"]),
        base,
        "baseline must contain the exact base commit"
    );
}

fn assert_delta_on_base(
    root: &Path,
    base: &str,
    candidate: &str,
    delta: &Published,
    baseline: &Published,
) {
    assert_baseline(root, base, baseline);
    let check = root.join("check.git");
    let path = artifact_path(root, delta);
    git(&check, &["bundle", "verify", "-q", path.to_str().unwrap()]);
    fetch_bundle(&check, &path, "refs/gate/candidate");
    assert_eq!(
        git(&check, &["rev-parse", "refs/gate/candidate"]),
        candidate,
        "delta must contain the exact candidate commit"
    );
    git(&check, &["merge-base", "--is-ancestor", base, candidate]);
}

#[test]
fn a_base_in_d6_candidate_only_in_bare_mirror() {
    let dir = Scratch::new("d6-fallback-a");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());
    let candidate = fixture.add_candidate();

    let (delta, baseline) = publish(
        &dir.0,
        &fixture.repo,
        &fixture.base,
        &candidate,
        cas,
        ledger,
    )
    .unwrap();
    let delta = delta.expect("different base and candidate need a delta");
    assert_delta_on_base(&dir.0, &fixture.base, &candidate, &delta, &baseline);
}

#[test]
fn b_neither_commit_in_d6_both_in_bare_mirror() {
    let dir = Scratch::new("d6-fallback-b");
    let fixture = GitFixture::new(&dir.0);
    let candidate = fixture.add_candidate();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();

    let (delta, baseline) = publish(
        &dir.0,
        &fixture.repo,
        &fixture.base,
        &candidate,
        cas,
        ledger,
    )
    .unwrap();
    let delta = delta.expect("different base and candidate need a delta");
    assert_delta_on_base(&dir.0, &fixture.base, &candidate, &delta, &baseline);
}

#[test]
fn c_both_commits_in_d6_without_a_bare_mirror() {
    let dir = Scratch::new("d6-fallback-c");
    let fixture = GitFixture::new(&dir.0);
    let candidate = fixture.add_candidate();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());
    let missing_repo = dir.0.join("no-bare-mirror.git");
    assert!(!missing_repo.exists());

    let (delta, baseline) = publish(
        &dir.0,
        &missing_repo,
        &fixture.base,
        &candidate,
        cas,
        ledger,
    )
    .unwrap();
    let delta = delta.expect("different base and candidate need a delta");
    assert_delta_on_base(&dir.0, &fixture.base, &candidate, &delta, &baseline);
}

#[test]
fn d_equal_base_and_candidate_missing_from_d6() {
    let dir = Scratch::new("d6-fallback-d");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let ledger = memory_ledger();

    let (delta, baseline) = publish(
        &dir.0,
        &fixture.repo,
        &fixture.base,
        &fixture.base,
        cas,
        ledger,
    )
    .unwrap();
    assert!(delta.is_none(), "equal commits have no delta");
    assert_baseline(&dir.0, &fixture.base, &baseline);
}

#[test]
fn e_candidate_missing_from_d6_and_bare_mirror_fails_closed() {
    let dir = Scratch::new("d6-fallback-e");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());
    let missing_candidate = "9".repeat(40);

    let error = publish(
        &dir.0,
        &fixture.repo,
        &fixture.base,
        &missing_candidate,
        cas,
        ledger,
    )
    .unwrap_err();
    assert!(
        error.contains(&format!(
            "commit {missing_candidate} missing from D6 RefLedger"
        )),
        "{error}"
    );
}

#[derive(Default)]
struct FailingLedger {
    inner: InMemoryRefLedger,
}

impl RefLedger for FailingLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        self.inner
            .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.inner.get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        _git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        Err(D6StoreError::Ledger(
            "synthetic snapshot lookup outage".to_string(),
        ))
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        self.inner
            .cas_ref(project, name, kind, expected, new_snapshot, reason)
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        self.inner
            .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.inner.list_refs(project)
    }
}

#[test]
fn f_ledger_error_fails_closed_without_bare_fallback() {
    let dir = Scratch::new("d6-fallback-f");
    let fixture = GitFixture::new(&dir.0);
    let candidate = fixture.add_candidate();
    let cas = cas(&dir.0);
    let ledger: DynRefLedger = Arc::new(FailingLedger::default());

    let error = publish(
        &dir.0,
        &fixture.repo,
        &fixture.base,
        &candidate,
        cas,
        ledger,
    )
    .unwrap_err();
    assert!(error.contains("ledger lookup"), "{error}");
    assert!(
        error.contains("synthetic snapshot lookup outage"),
        "{error}"
    );
}

#[test]
fn g_invalid_commit_hex_fails_closed() {
    let dir = Scratch::new("d6-fallback-g");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let ledger = memory_ledger();

    let error = publish(
        &dir.0,
        &fixture.repo,
        "not-a-commit",
        &"2".repeat(40),
        cas,
        ledger,
    )
    .unwrap_err();
    assert!(error.contains("invalid commit \"not-a-commit\""), "{error}");
}

/// Create a logging fake `git` executable under `dir` that appends every
/// invocation's arguments to `log` and exits successfully. It is installed on
/// the current test thread via the `controller_git` test seam (no process
/// `PATH` mutation, no `unsafe`), so the probe-vs-lock ordering test can
/// actively detect a `git cat-file` probe that runs before
/// `hold_safe_mirror` rejects an unsafe mirror.
#[cfg(unix)]
fn install_logging_fake_git(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let logger_dir = dir.join("git-probe-logger");
    std::fs::create_dir_all(&logger_dir).expect("git logger dir");
    let log = logger_dir.join("git-calls.log");
    let wrapper = logger_dir.join("git");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{log}\"\nexit 0\n",
        log = log.display()
    );
    std::fs::write(&wrapper, script).expect("write fake git");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake git");
    crate::sources::set_test_git_bin(Some(wrapper.clone()));
    (wrapper, log)
}

#[test]
fn h_unsafe_mirror_symlink_and_alternates_refused_before_probe() {
    let dir = Scratch::new("d6-fallback-h");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());
    let candidate = fixture.add_candidate();

    // Build BOTH unsafe mirrors and finish all their setup git calls BEFORE
    // installing the call logger, so the logger only observes the `publish`
    // calls under test.
    // 1. Symlink at mirror path pointing to a valid bare mirror.
    let symlink_repo = dir.0.join("symlink-mirror.git");
    std::os::unix::fs::symlink(&fixture.repo, &symlink_repo).unwrap();

    // 2. Real bare repository with objects/info/alternates borrowing objects.
    let alternates_repo = dir.0.join("alternates-mirror.git");
    std::fs::create_dir_all(&alternates_repo).unwrap();
    git(&alternates_repo, &["init", "-q", "--bare"]);
    std::fs::write(
        alternates_repo.join("objects/info/alternates"),
        format!("{}/objects\n", fixture.repo.display()),
    )
    .unwrap();

    // Active ordering detector: any controller git invocation on this thread
    // during the two publishes is recorded by the logging fake. Correct
    // hold-first validation spawns NO git probe for either unsafe mirror.
    #[cfg(unix)]
    let (_fake_git, git_log) = install_logging_fake_git(&dir.0);

    let symlink_err = publish(
        &dir.0,
        &symlink_repo,
        &fixture.base,
        &candidate,
        cas.clone(),
        ledger.clone(),
    )
    .unwrap_err();
    assert!(
        symlink_err.contains("missing from D6 RefLedger"),
        "{symlink_err}"
    );
    assert!(symlink_err.contains("unsafe bare mirror"), "{symlink_err}");

    let alternates_err = publish(
        &dir.0,
        &alternates_repo,
        &fixture.base,
        &candidate,
        cas,
        ledger,
    )
    .unwrap_err();
    assert!(
        alternates_err.contains("missing from D6 RefLedger"),
        "{alternates_err}"
    );
    assert!(
        alternates_err.contains("unsafe bare mirror"),
        "{alternates_err}"
    );

    #[cfg(unix)]
    {
        crate::sources::set_test_git_bin(None);
        let logged = std::fs::read_to_string(&git_log).unwrap_or_default();
        assert!(
            logged.trim().is_empty(),
            "no git probe (e.g. `git cat-file`) may run before hold_safe_mirror \
             rejects the unsafe mirror; observed fake-git calls:\n{logged}"
        );
    }
}

#[derive(Default)]
struct CountingLedger {
    inner: InMemoryRefLedger,
    oid_lookups: std::sync::atomic::AtomicUsize,
}

impl RefLedger for CountingLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        self.inner
            .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.inner.get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.oid_lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.get_snapshot_by_oid(git_oid)
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        self.inner
            .cas_ref(project, name, kind, expected, new_snapshot, reason)
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        self.inner
            .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.inner.list_refs(project)
    }
}

#[test]
fn i_d6_preflight_looks_up_base_once_before_upload() {
    let dir = Scratch::new("d6-fallback-i");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let counting = Arc::new(CountingLedger::default());
    import_into_d6(&fixture.repo, cas.as_ref(), counting.as_ref());
    counting
        .oid_lookups
        .store(0, std::sync::atomic::Ordering::SeqCst);
    let candidate = fixture.add_candidate();

    let (delta, baseline) = publish(
        &dir.0,
        &fixture.repo,
        &fixture.base,
        &candidate,
        cas,
        counting.clone(),
    )
    .unwrap();
    let delta = delta.expect("different base and candidate need a delta");
    assert_delta_on_base(&dir.0, &fixture.base, &candidate, &delta, &baseline);
    assert_eq!(
        counting
            .oid_lookups
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "preflight should query base and candidate once each"
    );
}

/// Create a fresh bare scratch repository whose `objects/info/alternates`
/// borrows `mirror`'s object database — the exact setup
/// [`Primary::export_d6_bundle`] uses on the both-commits-in-D6 path.
fn alternates_scratch(root: &Path, mirror: &Path, tag: &str) -> PathBuf {
    let scratch = root.join(format!("alt-scratch-{tag}"));
    std::fs::create_dir_all(&scratch).unwrap();
    git(&scratch, &["init", "-q", "--bare"]);
    let git_dir = git(
        mirror,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    );
    let mirror_objects = PathBuf::from(git_dir).join("objects");
    std::fs::create_dir_all(scratch.join("objects/info")).unwrap();
    std::fs::write(
        scratch.join("objects/info/alternates"),
        format!("{}\n", mirror_objects.display()),
    )
    .unwrap();
    scratch
}

/// Build the shared five-commit chain (c0 is the fixture's bootstrap commit,
/// c1..c4 are added here and pushed to the mirror) and return the OIDs
/// `[c0, c1, c2, c3, c4]`.
fn five_commit_chain(fixture: &GitFixture, prefix: &str) -> Vec<String> {
    let mut oids = vec![fixture.base.clone()];
    for step in 1..=4 {
        oids.push(fixture.add_commit(
            &format!("{prefix}-chain-{step}.txt"),
            &format!("{prefix} chain {step}\n"),
            &format!("{prefix} chain {step}"),
            true,
        ));
    }
    oids
}

/// J: a multi-commit chain where BOTH the base (c1, with c0 beneath it) and
/// the candidate (c4) are imported into D6 and the real bare mirror holds
/// the whole chain. The publish takes the new alternates path; the baseline
/// and delta bundles must both verify against a fresh consumer, with the
/// delta packing exactly the c2..c4 tail on top of the c1 prerequisite.
#[test]
fn j_full_chain_both_in_d6_real_mirror_produces_verifiable_bundles() {
    let dir = Scratch::new("d6-fallback-j");
    let fixture = GitFixture::new(&dir.0);
    let oids = five_commit_chain(&fixture, "j");
    let base = oids[1].clone();
    let candidate = oids[4].clone();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());

    let (delta, baseline) = publish(&dir.0, &fixture.repo, &base, &candidate, cas, ledger).unwrap();
    let delta = delta.expect("base and candidate differ: a delta is required");
    assert_delta_on_base(&dir.0, &base, &candidate, &delta, &baseline);

    let check = dir.0.join("check.git");
    let tail = git(
        &check,
        &[
            "rev-list",
            "--count",
            &format!("{base}..refs/gate/candidate"),
        ],
    );
    assert_eq!(tail, "3", "the delta carries exactly c2, c3 and c4");
}

/// K: when the alternates scratch can see every chain commit through the
/// mirror, the border export streams ZERO commits (`snapshots_exported == 0`)
/// while still projecting the exact ref OIDs; the end-to-end publish still
/// yields a verifiable baseline+delta (the bundle pack reads the borrowed
/// objects and records the base prerequisite).
#[test]
fn k_alternates_export_of_fully_held_chain_streams_zero_commits() {
    let dir = Scratch::new("d6-fallback-k");
    let fixture = GitFixture::new(&dir.0);
    let oids = five_commit_chain(&fixture, "k");
    let base = oids[1].clone();
    let candidate = oids[4].clone();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());

    let base_oid = GitOid::parse_hex(&base).unwrap();
    let candidate_oid = GitOid::parse_hex(&candidate).unwrap();
    let base_snap = ledger
        .get_snapshot_by_oid(&base_oid)
        .unwrap()
        .expect("base row");
    let candidate_snap = ledger
        .get_snapshot_by_oid(&candidate_oid)
        .unwrap()
        .expect("candidate row");

    let scratch = alternates_scratch(&dir.0, &fixture.repo, "k");
    let report = spawn_host::GitBorderAdapter::new()
        .export_refs(
            cas.as_ref(),
            Some(ledger.as_ref()),
            &scratch,
            &[
                BorderRefTarget {
                    git_ref: "refs/gate/base".to_string(),
                    snapshot: base_snap.id,
                },
                BorderRefTarget {
                    git_ref: "refs/gate/candidate".to_string(),
                    snapshot: candidate_snap.id,
                },
            ],
        )
        .expect("alternates export of a fully held chain");
    assert_eq!(
        report.snapshots_exported, 0,
        "every commit is held via alternates"
    );
    assert_eq!(report.refs["refs/gate/base"], base_oid);
    assert_eq!(report.refs["refs/gate/candidate"], candidate_oid);

    let (delta, baseline) = publish(&dir.0, &fixture.repo, &base, &candidate, cas, ledger).unwrap();
    let delta = delta.expect("base and candidate differ: a delta is required");
    assert_delta_on_base(&dir.0, &base, &candidate, &delta, &baseline);
}

/// L: the request mirror is stopped at c2 while D6 was imported from a
/// second, complete bare clone (`d6source.git`) through c4. The alternates
/// view of the lagging mirror holds only c0..c2, so classification plans the
/// missing c3/c4 tail from CAS and the published delta verifies against the
/// c2 baseline with exactly two new commits.
#[test]
fn l_lagging_mirror_exports_only_the_missing_tail_from_d6() {
    let dir = Scratch::new("d6-fallback-l");
    let fixture = GitFixture::new(&dir.0);
    // Advance the request mirror through c2, then keep committing c3/c4 only
    // in the seed work repository.
    let c1 = fixture.add_commit("l-chain-1.txt", "l chain 1\n", "l chain 1", true);
    let base = fixture.add_commit("l-chain-2.txt", "l chain 2\n", "l chain 2", true);
    let _c3 = fixture.add_commit("l-chain-3.txt", "l chain 3\n", "l chain 3", false);
    let candidate = fixture.add_commit("l-chain-4.txt", "l chain 4\n", "l chain 4", false);
    assert_eq!(git(&fixture.repo, &["rev-parse", "refs/heads/main"]), base);
    assert_eq!(c1.len(), 40);

    // A second bare clone of the complete seed history is the D6 source.
    let d6source = dir.0.join("d6source.git");
    git(
        &dir.0,
        &[
            "clone",
            "-q",
            "--bare",
            fixture.seed.to_str().unwrap(),
            d6source.to_str().unwrap(),
        ],
    );

    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&d6source, cas.as_ref(), ledger.as_ref());

    let (delta, baseline) = publish(&dir.0, &fixture.repo, &base, &candidate, cas, ledger).unwrap();
    let delta = delta.expect("base and candidate differ: a delta is required");
    assert_delta_on_base(&dir.0, &base, &candidate, &delta, &baseline);

    let check = dir.0.join("check.git");
    let tail = git(
        &check,
        &[
            "rev-list",
            "--count",
            &format!("{base}..refs/gate/candidate"),
        ],
    );
    assert_eq!(tail, "2", "only c3 and c4 are missing from the c2 mirror");
}

/// M: when BOTH base and candidate are already in D6, a tampered
/// `request.repo` (a symlink to a valid mirror, or a bare repo carrying an
/// `objects/info/alternates` pointer) is rejected by the new alternates path
/// itself with `unsafe bare mirror` — the error must not be the older
/// "missing from D6 RefLedger" fallback message.
#[test]
fn m_unsafe_mirror_with_both_commits_in_d6_fails_closed_on_hold() {
    let dir = Scratch::new("d6-fallback-m");
    let fixture = GitFixture::new(&dir.0);
    let candidate = fixture.add_candidate();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());

    // 1. Symlink at the mirror path pointing at the real bare mirror.
    let symlink_repo = dir.0.join("symlink-mirror.git");
    std::os::unix::fs::symlink(&fixture.repo, &symlink_repo).unwrap();
    let symlink_err = publish(
        &dir.0,
        &symlink_repo,
        &fixture.base,
        &candidate,
        cas.clone(),
        ledger.clone(),
    )
    .unwrap_err();
    assert!(symlink_err.contains("unsafe bare mirror"), "{symlink_err}");
    assert!(
        !symlink_err.contains("missing from D6 RefLedger"),
        "the both-in-D6 path must fail on the mirror hold, not the preflight: {symlink_err}"
    );

    // 2. A real bare repository whose alternates borrows the good mirror.
    let alternates_repo = dir.0.join("alternates-mirror.git");
    std::fs::create_dir_all(&alternates_repo).unwrap();
    git(&alternates_repo, &["init", "-q", "--bare"]);
    std::fs::write(
        alternates_repo.join("objects/info/alternates"),
        format!("{}/objects\n", fixture.repo.display()),
    )
    .unwrap();
    let alternates_err = publish(
        &dir.0,
        &alternates_repo,
        &fixture.base,
        &candidate,
        cas,
        ledger,
    )
    .unwrap_err();
    assert!(
        alternates_err.contains("unsafe bare mirror"),
        "{alternates_err}"
    );
    assert!(
        !alternates_err.contains("missing from D6 RefLedger"),
        "the both-in-D6 path must fail on the mirror hold, not the preflight: {alternates_err}"
    );
}

/// Run a git command against `dir` without asserting success; returns whether
/// it exited zero (used for negative object-presence probes).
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
        .is_ok_and(|output| output.status.success())
}

/// Recursively collect paths whose file name equals `name` (a leak check for
/// `objects/info/alternates` scratch files).
fn collect_named_files(root: &Path, name: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|found| found == name) {
            out.push(path.clone());
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_named_files(&path, name, out);
        }
    }
}

/// N Phase 3: a symlink standing in for the mirror path is an unsafe mirror;
/// the hold gate must reject it with `unsafe bare mirror` rather than the
/// ledger preflight or a silent CAS-only fallback.
fn assert_n_unsafe_symlink_fails_closed(
    root: &Path,
    fixture_repo: &Path,
    base: &str,
    candidate: &str,
    cas: Arc<CasMerkleStore>,
    ledger: DynRefLedger,
) {
    let symlink_repo = root.join("unsafe-symlink.git");
    std::os::unix::fs::symlink(fixture_repo, &symlink_repo).unwrap();
    let error = publish(root, &symlink_repo, base, candidate, cas, ledger).unwrap_err();
    assert!(error.contains("unsafe bare mirror"), "{error}");
    assert!(
        !error.contains("missing from D6 RefLedger"),
        "the both-in-D6 path must fail on the mirror gate, not preflight: {error}"
    );
}

/// N (R2 P1): a shallow bare mirror whose `shallow` boundary is the requested
/// base tip (holds c2..c4, lacks c1) is detected right after the safe hold and
/// the export switches to CAS-only, producing verifiable bundles with exactly
/// the c3/c4 delta tail. The same truncated object set with the `shallow`
/// marker removed reaches `git bundle create` through alternates and fails on
/// the missing c1 parent; the one-shot CAS-only retry then succeeds. An
/// unsafe symlink mirror still fails closed with `unsafe bare mirror`.
#[test]
fn n_shallow_and_incomplete_mirrors_fall_back_to_cas_only() {
    let dir = Scratch::new("d6-fallback-n");
    let fixture = GitFixture::new(&dir.0);
    let oids = five_commit_chain(&fixture, "n");
    // c0..c4 linear; a depth-3 shallow clone from c4 keeps c4,c3,c2 and marks
    // c2 (= oids[2]) as the shallow boundary — the requested base.
    let base = oids[2].clone();
    let candidate = oids[4].clone();

    let shallow = dir.0.join("shallow-mirror.git");
    // A plain local-path clone uses the hardlink transport and modern git
    // ignores `--depth` for it ("use file:// instead"); the file:// transport
    // honors the depth bound and writes the `shallow` boundary marker.
    let source_url = format!("file://{}", fixture.repo.display());
    let clone = spawn_host::test_git_command()
        .args(["clone", "-q", "--bare", "--depth=3"])
        .arg(&source_url)
        .arg(shallow.to_str().unwrap())
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "shallow clone: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    let shallow_marker =
        std::fs::read_to_string(shallow.join("shallow")).expect("shallow boundary marker");
    assert!(
        shallow_marker.lines().any(|line| line.trim() == base),
        "shallow marker must name the base tip {base}: {shallow_marker:?}"
    );
    assert!(
        !git_ok(
            &shallow,
            &["cat-file", "-e", &format!("{}^{{commit}}", oids[1])]
        ),
        "the pre-boundary parent c1 must be absent from the shallow mirror"
    );

    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());

    // Phase 1: the `shallow` file triggers the upfront CAS-only fallback.
    let (delta, baseline) = publish(
        &dir.0,
        &shallow,
        &base,
        &candidate,
        cas.clone(),
        ledger.clone(),
    )
    .unwrap();
    let delta = delta.expect("base and candidate differ: a delta is required");
    assert_delta_on_base(&dir.0, &base, &candidate, &delta, &baseline);
    assert_eq!(
        git(
            &dir.0.join("check.git"),
            &[
                "rev-list",
                "--count",
                &format!("{base}..refs/gate/candidate")
            ]
        ),
        "2",
        "CAS-only delta carries exactly c3 and c4"
    );

    // Phase 2: same truncated objects with the shallow marker removed. The
    // alternates attempt fails at bundle create; the CAS-only retry wins.
    let root2 = dir.0.join("phase2");
    std::fs::create_dir_all(&root2).unwrap();
    let truncated = root2.join("truncated-mirror.git");
    std::fs::rename(&shallow, &truncated).unwrap();
    std::fs::remove_file(truncated.join("shallow")).unwrap();
    assert!(!truncated.join("shallow").exists());
    assert!(
        !git_ok(
            &truncated,
            &["cat-file", "-e", &format!("{}^{{commit}}", oids[1])]
        ),
        "c1 stays absent after removing the shallow marker"
    );

    let (delta2, baseline2) = publish(
        &root2,
        &truncated,
        &base,
        &candidate,
        cas.clone(),
        ledger.clone(),
    )
    .unwrap();
    let delta2 = delta2.expect("base and candidate differ: a delta is required");
    assert_delta_on_base(&root2, &base, &candidate, &delta2, &baseline2);
    assert_eq!(
        git(
            &root2.join("check.git"),
            &[
                "rev-list",
                "--count",
                &format!("{base}..refs/gate/candidate")
            ]
        ),
        "2",
        "retried CAS-only delta carries exactly c3 and c4"
    );

    // Phase 3: an unsafe mirror is still a strict fail-closed error.
    assert_n_unsafe_symlink_fails_closed(&dir.0, &fixture.repo, &base, &candidate, cas, ledger);
}

/// O (R2 P1 bytes): a mirror object path containing a literal LF is rejected
/// with `unsafe bare mirror` before any alternates scratch directory or file
/// is written (no newline-split alternate entry, no lossy UTF-8).
#[test]
fn o_mirror_path_with_newline_fails_closed_without_alternates_file() {
    let dir = Scratch::new("d6-fallback-o");
    let fixture = GitFixture::new(&dir.0);
    let candidate = fixture.add_candidate();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());

    let weird = dir.0.join("mirror\nwith-newline.git");
    std::fs::create_dir_all(&weird).unwrap();
    git(&weird, &["init", "-q", "--bare"]);
    assert!(
        weird.join("HEAD").is_file(),
        "the newline path is a valid bare repo"
    );

    let error = publish(&dir.0, &weird, &fixture.base, &candidate, cas, ledger).unwrap_err();
    assert!(error.contains("unsafe bare mirror"), "{error}");
    assert!(
        error.contains("cannot be represented safely in Git alternates"),
        "{error}"
    );

    let mut alternates_files = Vec::new();
    collect_named_files(&dir.0, "alternates", &mut alternates_files);
    assert!(
        alternates_files.is_empty(),
        "no alternates scratch file may be written for an unsafe path: {alternates_files:?}"
    );
}

/// P (R2 P2): a dangling `.sources` symlink — the mirror path's parent is a
/// link to a nonexistent target — makes the final-component lstat fail with
/// `NotFound`; the parent-link check routes through `hold_safe_mirror`,
/// which rejects the link layout with `unsafe bare mirror` instead of a
/// silent CAS-only fallback.
#[test]
fn p_dangling_sources_parent_symlink_fails_closed() {
    let dir = Scratch::new("d6-fallback-p");
    let fixture = GitFixture::new(&dir.0);
    let candidate = fixture.add_candidate();
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());

    let project = dir.0.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let dangling_target = dir.0.join("missing-sources-target");
    std::os::unix::fs::symlink(&dangling_target, project.join(".sources")).unwrap();
    let mirror = project.join(".sources").join("mirror.git");
    assert!(matches!(
        std::fs::symlink_metadata(&mirror),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(
        std::fs::symlink_metadata(project.join(".sources"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    let error = publish(&dir.0, &mirror, &fixture.base, &candidate, cas, ledger).unwrap_err();
    assert!(error.contains("unsafe bare mirror"), "{error}");
}

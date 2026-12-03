#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use spawn_cas::{Digest, GitOid};
use spawn_host::workspace::DynRefLedger;
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, InMemoryRefLedger, LedgerRef, LedgerSnapshot,
    RefLedger,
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

#[test]
fn h_unsafe_mirror_symlink_and_alternates_refused_before_probe() {
    let dir = Scratch::new("d6-fallback-h");
    let fixture = GitFixture::new(&dir.0);
    let cas = cas(&dir.0);
    let ledger = memory_ledger();
    import_into_d6(&fixture.repo, cas.as_ref(), ledger.as_ref());
    let candidate = fixture.add_candidate();

    // 1. Symlink at mirror path pointing to a valid bare mirror must fail closed
    //    before any git cat-file probe.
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
    assert!(
        symlink_err.contains("missing from D6 RefLedger"),
        "{symlink_err}"
    );
    assert!(symlink_err.contains("unsafe bare mirror"), "{symlink_err}");

    // 2. Real bare repository with objects/info/alternates borrowing objects
    //    from fixture.repo must fail closed under hold_safe_mirror.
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
        alternates_err.contains("missing from D6 RefLedger"),
        "{alternates_err}"
    );
    assert!(
        alternates_err.contains("unsafe bare mirror"),
        "{alternates_err}"
    );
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

//! End-to-end Single-Truth Chain Gate suite across all 4 seams:
//! FeatureMap proposition -> Auto-derived Contract -> Mandatory verify_chain
//! Landing Gate -> Single-Truth /api/features (PostgreSQL + Git + D6 + Ed25519).

#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_cas::{Digest, GcFenceBinding, GitOid, Store};
use spawn_core::coord::{
    Acceptance, AttestationKind, AttestationStatement, BaseRef, Canonical, ChainBundle,
    FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath, MergeCandidateBinding, NonEmpty,
    Outcome, RepoPath, ResultMerge, Sha256, Text, attestation_statement_bytes,
    merkle_changes_digest,
};
use spawn_core::id::CommitId;
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, GitBorderAdapter, LedgerRef, LedgerSnapshot,
    RefLedger, bind_store_gc_fence,
};
use spawn_node_proto::SigningKey;
use spawn_postgres::testing::{TestSchema, test_connect_options};
use spawn_postgres::{PostgresStore, RefKind, SnapshotRow, evidence_record_digest};

const SPAWN_BIN: &str = env!("CARGO_BIN_EXE_spawn");

struct ScratchDir(PathBuf);
impl ScratchDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spawn-w2-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn schema_url(s: &TestSchema) -> String {
    let b = s.url();
    format!(
        "{b}{}options=-csearch_path%3D{}",
        if b.contains('?') { '&' } else { '?' },
        s.name()
    )
}
fn repo_root() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::canonicalize(&p).unwrap_or(p)
}
fn pstr(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
fn json_out(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap()
}

fn git_cmd(args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .args(args)
        .env("GIT_AUTHOR_NAME", "w2-e2e")
        .env("GIT_AUTHOR_EMAIL", "w2@example.invalid")
        .env("GIT_COMMITTER_NAME", "w2-e2e")
        .env("GIT_COMMITTER_EMAIL", "w2@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, msg: &str) -> String {
    let r = pstr(repo);
    git_cmd(&["-C", &r, "add", "-A"]);
    git_cmd(&[
        "-C",
        &r,
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        msg,
    ]);
    git_cmd(&["-C", &r, "rev-parse", "HEAD"])
}

fn source_main_oid(src: &Path) -> String {
    git_cmd(&["--git-dir", &pstr(src), "rev-parse", "refs/heads/main"])
}

fn le(e: impl std::fmt::Display) -> D6StoreError {
    D6StoreError::Ledger(e.to_string())
}
fn ds(v: &[Digest]) -> Vec<String> {
    v.iter().map(Digest::to_string).collect()
}

struct TestPgRefLedger(Arc<PostgresStore>);
impl TestPgRefLedger {
    const fn to_pg(k: D6RefKind) -> RefKind {
        match k {
            D6RefKind::Main => RefKind::Main,
            D6RefKind::Branch => RefKind::Branch,
            D6RefKind::Wip => RefKind::Wip,
            D6RefKind::Tag => RefKind::Tag,
        }
    }
    const fn from_pg(k: RefKind) -> D6RefKind {
        match k {
            RefKind::Main => D6RefKind::Main,
            RefKind::Branch => D6RefKind::Branch,
            RefKind::Wip => D6RefKind::Wip,
            RefKind::Tag => D6RefKind::Tag,
        }
    }
    fn parse(r: SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
        let parents = r
            .parents
            .iter()
            .map(|s| Digest::parse(s))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(LedgerSnapshot {
            id: Digest::parse(&r.id)?,
            git_oid: GitOid::parse_hex(&r.git_oid)?,
            tree: Digest::parse(&r.tree)?,
            parents,
            project: r.project,
            created_at_ms: r.created_at_ms,
        })
    }
    fn map_rows(rows: Vec<SnapshotRow>) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        rows.into_iter()
            .map(|r| Self::parse(r).map(|s| (s.id.clone(), s)))
            .collect()
    }
}
impl RefLedger for TestPgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        proj: &str,
        ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let (is, os, ts, ps) = (id.to_string(), oid.to_hex(), tree.to_string(), ds(parents));
        Ok(Digest::parse(
            &self
                .0
                .record_snapshot(&is, &os, &ts, &ps, proj, ms)
                .map_err(le)?,
        )?)
    }
    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot(&id.to_string())
            .map_err(le)?
            .map(Self::parse)
            .transpose()
    }
    fn get_snapshot_by_oid(&self, oid: &GitOid) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot_by_oid(&oid.to_hex())
            .map_err(le)?
            .map(Self::parse)
            .transpose()
    }
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        Self::map_rows(self.0.snapshots_by_ids(&ds(ids)).map_err(le)?)
    }
    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        self.0
            .snapshot_reaches(&ds(roots), &target.to_string())
            .map_err(le)
    }
    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        self.0
            .reachable_snapshots(&ds(roots))
            .map_err(le)?
            .into_iter()
            .map(|id| Digest::parse(&id).map_err(le))
            .collect()
    }
    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        Self::map_rows(self.0.reachable_snapshot_rows(&ds(roots)).map_err(le)?)
    }
    fn cas_ref(
        &self,
        proj: &str,
        name: &str,
        kind: D6RefKind,
        exp: Option<&Digest>,
        new_s: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let (e, ns) = (exp.map(Digest::to_string), new_s.to_string());
        u64::try_from(
            self.0
                .cas_ref(proj, name, Self::to_pg(kind), e.as_deref(), &ns, reason)
                .map_err(le)?,
        )
        .map_err(|_| le("neg"))
    }
    fn land_main_ref(
        &self,
        proj: &str,
        name: &str,
        exp: Option<&Digest>,
        new_s: &Digest,
        task: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let (e, ns) = (exp.map(Digest::to_string), new_s.to_string());
        u64::try_from(
            self.0
                .land_main_ref(proj, name, e.as_deref(), &ns, task, reason)
                .map_err(le)?,
        )
        .map_err(|_| le("neg"))
    }
    fn list_refs(&self, proj: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.0
            .list_refs(proj)
            .map_err(le)?
            .into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: Self::from_pg(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }
    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0.list_d6_projects().map_err(le)
    }
    fn retire_project_refs(&self, proj: &str, reason: &str) -> Result<usize, D6StoreError> {
        usize::try_from(self.0.retire_project_refs(proj, reason).map_err(le)?)
            .map_err(|_| le("neg"))
    }
}

#[derive(Clone, Copy)]
enum GateSigningMode<'a> {
    Valid,
    TamperedDummy,
    UntrustedKey(&'a SigningKey),
}

struct TruthE2eEnv {
    _scratch: ScratchDir,
    _schema: TestSchema,
    db_url: String,
    store: Arc<PostgresStore>,
    base_dir: PathBuf,
    ws_root: PathBuf,
    thin_ws_root: PathBuf,
    cas_dir: PathBuf,
    source_git: PathBuf,
    mission_id: i64,
    anchors_path: PathBuf,
    gate_key: SigningKey,
    verifier: &'static str,
    verifier_digest: Sha256,
    cas_merkle: CasMerkleStore,
    ledger: TestPgRefLedger,
}

fn init_seed_bare_repo(base_dir: &Path) -> PathBuf {
    let seed = base_dir.join("seed");
    fs::create_dir_all(&seed).unwrap();
    git_cmd(&["init", "-q", "--initial-branch=main", &pstr(&seed)]);
    for (rel, body) in [
        (".github/workflows/docs-check.yml", "name: docs\n"),
        (".gitignore", "/target\n"),
        ("Cargo.lock", "# v1\n"),
        ("Cargo.toml", "[workspace]\nmembers = []\n"),
        ("clippy.toml", "msrv = \"1.95\"\n"),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.95.0\"\n"),
        ("rustfmt.toml", "edition = \"2024\"\n"),
        ("scripts/release-spawn.sh", "#!/usr/bin/env bash\nexit 0\n"),
        (
            "scripts/fleet-build-manifest.sh",
            "#!/usr/bin/env bash\nexit 0\n",
        ),
        (
            "scripts/test-release-spawn.sh",
            "#!/usr/bin/env bash\nexit 0\n",
        ),
        (
            "scripts/test-fleet-build-manifest.sh",
            "#!/usr/bin/env bash\nexit 0\n",
        ),
        ("deploy/self-upgrade.sh", "#!/usr/bin/env bash\nexit 0\n"),
        ("crates/other/outside.rs", "pub fn outside() -> i32 { 1 }\n"),
    ] {
        let p = seed.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(&p, body).unwrap();
    }
    commit_all(&seed, "w2 base");
    let source_git = base_dir.join("source.git");
    git_cmd(&["clone", "-q", "--bare", &pstr(&seed), &pstr(&source_git)]);
    source_git
}

impl TruthE2eEnv {
    fn new(tag: &str) -> Self {
        let (scratch, schema) = (ScratchDir::new(tag), TestSchema::new(tag));
        let db_url = schema_url(&schema);
        let store = Arc::new(
            PostgresStore::connect_in_schema_with_options(
                schema.url(),
                &schema,
                &test_connect_options(),
            )
            .unwrap(),
        );
        let base_dir = scratch.0.clone();
        let (ws_root, thin_ws_root) = (base_dir.join("ws"), base_dir.join("thin-empty"));
        let cas_dir = ws_root.join(".d6/cas");
        fs::create_dir_all(&cas_dir).unwrap();
        fs::create_dir_all(&thin_ws_root).unwrap();
        Store::open(&cas_dir).unwrap();
        let cas_merkle = CasMerkleStore::open(&cas_dir).unwrap();
        let id = store.database_identity().unwrap();
        bind_store_gc_fence(
            &cas_merkle,
            &GcFenceBinding {
                db_system_id: id.db_system_id,
                db_oid: id.db_oid,
                schema_name: id.schema_name,
            },
        )
        .unwrap();

        let source_git = init_seed_bare_repo(&base_dir);
        let ledger = TestPgRefLedger(Arc::clone(&store));
        GitBorderAdapter::new()
            .import_bare_repo(&cas_merkle, &ledger, "w2-e2e", &source_git, "w2-base")
            .unwrap();

        let backlog = base_dir.join("backlog");
        fs::create_dir_all(&backlog).unwrap();
        let reg = repo_root().join("docs/feature-map/registry.json");
        let mission_id = store
            .mission_add("Wave 2 E2E", &json!([pstr(&source_git)]), "human")
            .unwrap();
        store
            .mission_configure(
                mission_id,
                Some("/bin/true"),
                "gate",
                None,
                Some(
                    &json!({"backlog": pstr(&backlog), "resident": "rsi", "features": pstr(&reg)}),
                ),
                &[],
            )
            .unwrap();

        let (gate_key, verifier, verifier_digest) = (
            SigningKey::from_seed(&[71u8; 32]).unwrap(),
            "gate-w2-e2e",
            Sha256::of(b"w2-gate-runner-v1"),
        );
        let anchors_path = base_dir.join("trust-anchors.json");
        fs::write(&anchors_path, serde_json::to_vec(&json!({"gate_keys": {verifier: gate_key.public_key().to_b64u()}, "gate_verifier_digests": {verifier: [verifier_digest.to_string()]}, "review_keys": {}, "producer_keys": {}})).unwrap()).unwrap();
        Self {
            _scratch: scratch,
            _schema: schema,
            db_url,
            store,
            base_dir,
            ws_root,
            thin_ws_root,
            cas_dir,
            source_git,
            mission_id,
            anchors_path,
            gate_key,
            verifier,
            verifier_digest,
            cas_merkle,
            ledger,
        }
    }

    fn run_spawn_in(
        &self,
        cwd: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        extra: &[(&str, &str)],
    ) -> Output {
        let (home, xdg) = (self.base_dir.join("cli-h"), self.base_dir.join("cli-x"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        let mut cmd = Command::new(SPAWN_BIN);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_DATABASE_URL", &self.db_url)
            .env("SPAWN_WORKSPACE_ROOT", &self.ws_root)
            .env("SPAWN_D6_CAS_DIR", &self.cas_dir)
            .env("SPAWN_TRUST_ANCHORS_FILE", &self.anchors_path)
            .envs(extra.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(bytes) = stdin {
            let mut ch = cmd.stdin(Stdio::piped()).spawn().unwrap();
            ch.stdin.take().unwrap().write_all(bytes).unwrap();
            ch.wait_with_output().unwrap()
        } else {
            cmd.stdin(Stdio::null()).output().unwrap()
        }
    }

    fn run_spawn(&self, args: &[&str], stdin: Option<&[u8]>, extra: &[(&str, &str)]) -> Output {
        self.run_spawn_in(&self.base_dir, args, stdin, extra)
    }

    fn import_d6(&self, reason: &str) {
        GitBorderAdapter::new()
            .import_bare_repo(
                &self.cas_merkle,
                &self.ledger,
                "w2-e2e",
                &self.source_git,
                reason,
            )
            .unwrap();
    }

    fn snap(&self, sha: &str) -> Sha256 {
        self.store
            .get_snapshot_by_oid(sha)
            .unwrap()
            .unwrap()
            .id
            .parse()
            .unwrap()
    }

    fn deploy(&self, head: &str) -> i64 {
        self.store.deploy_record(&json!({"type": "deploy.finished", "ok": true, "head": head, "by": "landing", "reason": ""})).unwrap()
    }

    fn admin(&self) -> postgres::Client {
        postgres::Client::connect(&self.db_url, postgres::NoTls).unwrap()
    }

    fn push_main(&self, tag: &str, rel: &str, body: &str) -> String {
        let dir = self.base_dir.join(tag);
        git_cmd(&["clone", "-q", &pstr(&self.source_git), &pstr(&dir)]);
        let p = dir.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(&p, body).unwrap();
        let sha = commit_all(&dir, tag);
        git_cmd(&[
            "-C",
            &pstr(&dir),
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/main",
        ]);
        sha
    }

    fn assign_parent(&self, worker: &str, leases: &Value) -> i64 {
        let p = self.base_dir.join(format!("parent-{worker}.json"));
        fs::write(&p, serde_json::to_vec(&json!({"goal": "Parent", "leases": leases, "invariants": [{"type": "leases_respected"}, {"type": "no_build_time_code"}], "acceptance": [{"type": "check", "name": "clippy"}]})).unwrap()).unwrap();
        let (ms, ps, cas) = (self.mission_id.to_string(), pstr(&p), pstr(&self.cas_dir));
        let out = self.run_spawn(
            &[
                "task",
                "assign",
                "--mission",
                &ms,
                "--kind",
                "ephemeral",
                "--worker",
                worker,
                "--contract-file",
                &ps,
                "--cas-dir",
                &cas,
                "--again",
            ],
            None,
            &[],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        json_out(&out)["task"].as_i64().unwrap()
    }

    fn split(&self, parent: i64, spec: &Value, tag: &str) -> Output {
        let p = self.base_dir.join(format!("split-{tag}.json"));
        fs::write(&p, serde_json::to_vec(spec).unwrap()).unwrap();
        let (id, ps, cas) = (parent.to_string(), pstr(&p), pstr(&self.cas_dir));
        self.run_spawn(
            &["task", "split", &id, "--split-file", &ps, "--cas-dir", &cas],
            None,
            &[],
        )
    }

    fn setup_forked_pair(&self, tag: &str) -> (i64, i64, i64, String) {
        let leases = json!([{"path": {"file": "clippy.toml"}, "mode": "exclusive"}, {"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}]);
        let pid = self.assign_parent(&format!("w-p-{tag}"), &leases);
        let inv = json!([{"type": "leases_respected"}, {"type": "no_build_time_code"}]);
        let acc = json!([{"type": "check", "name": "clippy"}]);
        let out = self.split(pid, &json!({"parent_budget": 100, "children": [
            {"worker": format!("w-c1-{tag}"), "goal": "c1", "leases": [{"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 40},
            {"worker": format!("w-c2-{tag}"), "goal": "c2", "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 60}
        ]}), tag);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let b = json_out(&out);
        (
            pid,
            b["children"][0]["task"].as_i64().unwrap(),
            b["children"][1]["task"].as_i64().unwrap(),
            b["parent_contract"].as_str().unwrap().into(),
        )
    }

    fn assign_feature_ok(&self, worker: &str, feature: &str, default_reg: bool) -> (i64, Value) {
        let (ms, cas, reg) = (
            self.mission_id.to_string(),
            pstr(&self.cas_dir),
            pstr(&repo_root().join("docs/feature-map/registry.json")),
        );
        let mut args = vec![
            "task",
            "assign",
            "--mission",
            &ms,
            "--kind",
            "ephemeral",
            "--worker",
            worker,
            "--feature",
            feature,
            "--cas-dir",
            &cas,
            "--again",
        ];
        if !default_reg {
            args.extend(["--registry", &reg]);
        }
        let cwd = if default_reg {
            repo_root()
        } else {
            self.base_dir.clone()
        };
        let out = self.run_spawn_in(&cwd, &args, None, &[]);
        assert!(
            out.status.success(),
            "assign {feature}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body = json_out(&out);
        (body["task"].as_i64().unwrap(), body)
    }

    fn task_agent_id(&self, task_id: i64) -> String {
        self.store.mission_board(50).unwrap()["missions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == self.mission_id)
            .unwrap()["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == task_id)
            .unwrap()["agent_id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn produce_commit_at(
        &self,
        task_id: i64,
        base: Option<&str>,
        rel_file: &str,
        content: &str,
        tag: &str,
    ) -> String {
        let agent = self.task_agent_id(task_id);
        let dir = self.base_dir.join(format!("work-t{task_id}-{tag}"));
        let ds = pstr(&dir);
        git_cmd(&["clone", "-q", &pstr(&self.source_git), &ds]);
        if let Some(b) = base {
            git_cmd(&["-C", &ds, "checkout", "-q", b]);
        }
        let t = dir.join(rel_file);
        if let Some(p) = t.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&t, content).unwrap();
        let sha = commit_all(&dir, &format!("{agent} edits {rel_file}"));
        git_cmd(&[
            "-C",
            &ds,
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/spawn/tasks/{task_id}/head"),
            &format!("HEAD:refs/heads/spawn/{agent}"),
        ]);
        self.import_d6(&format!("cand-{task_id}-{tag}"));
        sha
    }

    fn produce_commit(&self, task_id: i64, rel_file: &str, content: &str) -> String {
        self.produce_commit_at(
            task_id,
            None,
            rel_file,
            content,
            &self.task_agent_id(task_id),
        )
    }

    fn merge(&self, tid: i64, base: &str, hsha: &str, tag: &str) -> String {
        let ds = pstr(&self.base_dir.join(format!("merge-{tid}-{tag}")));
        git_cmd(&["clone", "-q", &pstr(&self.source_git), &ds]);
        git_cmd(&["-C", &ds, "checkout", "-q", base]);
        git_cmd(&[
            "-C",
            &ds,
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-q",
            "-m",
            "reconverge",
            hsha,
        ]);
        let m = git_cmd(&["-C", &ds, "rev-parse", "HEAD"]);
        git_cmd(&[
            "-C",
            &ds,
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/spawn/m-{tid}-{tag}"),
        ]);
        self.import_d6(&format!("merge-{tid}-{tag}"));
        m
    }

    fn deliver_and_seal_handoff(&self, task_id: i64, cand_sha: &str, rel_file: &str) -> Sha256 {
        self.store.task_delivered(task_id, 1).unwrap();
        let held = self.store.task_contract_held(task_id).unwrap().unwrap();
        let h = HandoffPacket {
            task: task_id,
            contract: held.digest,
            commit: CommitId::new(cand_sha).unwrap(),
            outcome: Outcome::Done {},
            summary: Text::new(format!("done {rel_file}")).unwrap(),
            facts: vec![],
            artifacts: vec![],
            touched: BTreeSet::from([RepoPath::new(rel_file).unwrap()]),
            open: vec![],
        };
        let d = h.digest().unwrap();
        assert!(self.store.task_reported_handoff(&h).unwrap());
        d
    }

    fn export_chain_many(&self, ids: &[i64]) -> Output {
        let joined = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        self.run_spawn(
            &[
                "context",
                "export-chain",
                "--tasks",
                &joined,
                "--cas-dir",
                &pstr(&self.cas_dir),
            ],
            None,
            &[],
        )
    }
    fn export_chain(&self, task_id: i64) -> Output {
        self.export_chain_many(&[task_id])
    }
    fn verify_chain_stdin(&self, bytes: &[u8]) -> Output {
        self.run_spawn(
            &[
                "context",
                "verify-chain",
                "--trust-anchors",
                &pstr(&self.anchors_path),
                "-",
            ],
            Some(bytes),
            &[],
        )
    }

    fn sign_and_record_gate(
        &self,
        tid: i64,
        (jbase, hsha, rsha): (&str, &str, &str),
        hdig: Sha256,
        merged: bool,
        mode: GateSigningMode<'_>,
    ) {
        let held = self.store.task_contract_held(tid).unwrap().unwrap();
        let exp = self.export_chain(tid);
        assert!(exp.status.success());
        let bundle: ChainBundle = serde_json::from_slice(&exp.stdout).unwrap();
        let rsnap = self.snap(rsha);
        let result_merge = if merged {
            let (js, hs) = (self.snap(jbase), self.snap(hsha));
            ResultMerge::Merged(MergeCandidateBinding {
                base_snapshot: held.contract.base.snapshot,
                judged_base: BaseRef {
                    commit: CommitId::new(jbase).unwrap(),
                    snapshot: js,
                },
                handoff_commit: CommitId::new(hsha).unwrap(),
                handoff_snapshot: hs,
                result_parents: NonEmpty::new(vec![js, hs]).unwrap(),
            })
        } else {
            ResultMerge::Direct {}
        };
        let mut g = json!({"type": "task.gated", "id": tid, "verdict": "accepted", "revision": 0, "base": jbase, "candidate": rsha, "handoff_commit": hsha, "handoff_digest": hdig.to_string(), "verifier": self.verifier, "verifier_digest": self.verifier_digest.to_string(), "log": "ok"});
        let ev = evidence_record_digest("task.gated", &g).unwrap();
        let sign = |k: &SigningKey| {
            let stmt = AttestationStatement {
                contract: held.digest,
                handoff: hdig,
                producer: Text::new(self.task_agent_id(tid)).unwrap(),
                result: BaseRef {
                    commit: CommitId::new(rsha).unwrap(),
                    snapshot: rsnap,
                },
                result_merge: result_merge.clone(),
                acceptance: held.contract.acceptance.clone(),
                merkle_changes_digest: merkle_changes_digest(
                    &bundle.links.as_slice()[0].merkle_changes,
                ),
                signer: Text::new(self.verifier).unwrap(),
                kind: AttestationKind::Gate {
                    verifier_digest: self.verifier_digest,
                    evidence_digest: ev,
                },
            };
            k.sign_b64u(&attestation_statement_bytes(&stmt).unwrap())
        };
        g["attestation_signature"] = json!(match mode {
            GateSigningMode::Valid => sign(&self.gate_key),
            GateSigningMode::TamperedDummy => "S".repeat(86),
            GateSigningMode::UntrustedKey(k) => sign(k),
        });
        self.store.integrator_record(&g).unwrap();
    }

    fn record_gate_verdict(
        &self,
        tid: i64,
        base: &str,
        cand: &str,
        hdig: Sha256,
        mode: GateSigningMode<'_>,
    ) {
        self.sign_and_record_gate(tid, (base, cand, cand), hdig, false, mode);
    }

    fn execute_candidate_and_gate(
        &self,
        w: &str,
        feat: &str,
        file: &str,
        body: &str,
        mode: GateSigningMode<'_>,
        def_reg: bool,
    ) -> (i64, String, String) {
        let base = source_main_oid(&self.source_git);
        let (tid, j) = self.assign_feature_ok(w, feat, def_reg);
        assert_eq!(j["contract"]["base"], base);
        let cand = self.produce_commit(tid, file, body);
        let hd = self.deliver_and_seal_handoff(tid, &cand, file);
        self.record_gate_verdict(tid, &base, &cand, hd, mode);
        (tid, base, cand)
    }

    fn task_land(&self, tid: i64) -> Output {
        self.run_spawn(
            &[
                "task",
                "land",
                "--id",
                &tid.to_string(),
                "--ff-only",
                "--root",
                &pstr(&self.ws_root),
            ],
            None,
            &[],
        )
    }

    fn land_direct(&self, tid: i64, from: &str, to: &str) {
        let out = self.task_land(tid);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.store
            .integrator_record(&json!({"type": "task.landed", "id": tid, "from": from, "to": to}))
            .unwrap();
    }

    fn land_merged(&self, tid: i64, from: &str, to: &str, multi: &ChainBundle, idx: usize) {
        git_cmd(&[
            "--git-dir",
            &pstr(&self.source_git),
            "update-ref",
            "refs/heads/main",
            to,
            from,
        ]);
        let held = self.store.task_contract_held(tid).unwrap().unwrap();
        let (parents, splits) = self
            .store
            .get_split_provenance_for_contracts(&[held.digest])
            .unwrap();
        let single = ChainBundle {
            anchor: multi.links[idx].judged_base().clone(),
            links: NonEmpty::new(vec![multi.links[idx].clone()]).unwrap(),
            parent_contracts: parents,
            splits,
            protected_paths: vec![],
            protected_lists: multi.protected_lists.clone(),
        };
        let val = serde_json::to_value(&single).unwrap();
        let v = json_out(&self.verify_chain_stdin(val.to_string().as_bytes()));
        let dig: Sha256 = serde_json::from_value(v["receipt"]["chain_digest"].clone()).unwrap();
        self.store
            .save_chain_bundle(tid, &dig.to_string(), &val)
            .unwrap();
        self.store
            .integrator_record(&json!({"type": "task.landed", "id": tid, "from": from, "to": to}))
            .unwrap();
    }

    fn land_fork_out_of_order(&self, c1: i64, c2: i64, s0: &str) -> (String, String) {
        let h1 = self.produce_commit_at(
            c1,
            Some(s0),
            "scripts/release-spawn.sh",
            "#!/usr/bin/env bash\necho c1\n",
            "c1",
        );
        let hd1 = self.deliver_and_seal_handoff(c1, &h1, "scripts/release-spawn.sh");
        let s1 =
            self.produce_commit_at(c2, Some(s0), "clippy.toml", "msrv = \"1.95\"\n# c2\n", "c2");
        let hd2 = self.deliver_and_seal_handoff(c2, &s1, "clippy.toml");
        self.record_gate_verdict(c2, s0, &s1, hd2, GateSigningMode::Valid);
        self.land_direct(c2, s0, &s1);
        let s2 = self.merge(c1, &s1, &h1, "c1");
        self.sign_and_record_gate(c1, (&s1, &h1, &s2), hd1, true, GateSigningMode::Valid);
        let exp = self.export_chain_many(&[c2, c1]);
        assert!(exp.status.success());
        let bundle: ChainBundle = serde_json::from_slice(&exp.stdout).unwrap();
        let vj = json_out(&self.verify_chain_stdin(&exp.stdout));
        assert_eq!(
            (
                &vj["ok"],
                &vj["receipt"]["link_count"],
                &vj["receipt"]["head"]["commit"]
            ),
            (&json!(true), &json!(2), &json!(s2))
        );
        self.land_merged(c1, &s1, &s2, &bundle, 1);
        (s1, s2)
    }

    fn serve(&self, thin: bool) -> ServeProcess {
        let (var, ws, cas, tag) = if thin {
            ("SPAWN_DATABASE_URL", &self.thin_ws_root, None, "thin")
        } else {
            (
                "SPAWN_SERVE_DATABASE_URL",
                &self.ws_root,
                Some(self.cas_dir.as_path()),
                "full",
            )
        };
        ServeProcess::start(
            var,
            &self.db_url,
            ws,
            cas,
            &self.anchors_path,
            &self.base_dir,
            tag,
        )
    }

    fn fetch(&self, srv: &mut ServeProcess) -> Value {
        let (st, body) = srv.get(&format!("/api/features?mission={}", self.mission_id));
        assert_eq!(st, 200, "body={body}");
        serde_json::from_str(&body).unwrap()
    }
    fn fetch_api(&self, thin: bool) -> Value {
        self.fetch(&mut self.serve(thin))
    }
    fn truth(&self, thin: bool, id: &str) -> Value {
        feature_row(&self.fetch_api(thin), id)["single_truth"].clone()
    }
}

fn feature_row<'a>(api: &'a Value, id: &str) -> &'a Value {
    api["missions"][0]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap()
}

fn synth_undef_registry(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, json!({"schema_version": 1, "initiative_id": "d", "boundary": {"project_name": "D", "description": "", "included_categories": [], "exclusions": []}, "features": [{"id": "cap-undef", "title": "U", "kind": "capability", "summary": "", "files": ["clippy.toml"]}]}).to_string()).unwrap();
    p
}

struct ServeProcess {
    child: Child,
    log_path: PathBuf,
}
impl ServeProcess {
    fn start(
        db_var: &str,
        db_url: &str,
        ws: &Path,
        cas: Option<&Path>,
        anchors: &Path,
        scratch: &Path,
        tag: &str,
    ) -> Self {
        let (home, xdg) = (
            scratch.join(format!("h-{tag}")),
            scratch.join(format!("x-{tag}")),
        );
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        let log_path = scratch.join(format!("serve-{tag}.log"));
        let log = fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(SPAWN_BIN);
        cmd.arg("serve")
            .current_dir(ws)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_SERVE_ADDRESS", "127.0.0.1:0")
            .env(db_var, db_url)
            .env("SPAWN_WORKSPACE_ROOT", ws)
            .env("SPAWN_TRUST_ANCHORS_FILE", anchors)
            .env("SPAWN_MISSION_REPO", scratch.join("source.git"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        if let Some(c) = cas {
            cmd.env("SPAWN_D6_CAS_DIR", c);
        }
        if let Some(p) = std::env::var_os("PGPASSFILE") {
            cmd.env("PGPASSFILE", p);
        }
        Self {
            child: cmd.spawn().unwrap(),
            log_path,
        }
    }
    fn get(&mut self, pq: &str) -> (u16, String) {
        let dl = Instant::now() + Duration::from_secs(30);
        let port = loop {
            if let Ok(Some(st)) = self.child.try_wait() {
                panic!(
                    "serve exited ({st}): {}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                );
            }
            if let Ok(txt) = fs::read_to_string(&self.log_path)
                && let Some(i) = txt.find("serve: http://127.0.0.1:")
                && let Ok(p) = txt[i + 24..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u16>()
            {
                break p;
            }
            assert!(Instant::now() < dl, "serve timeout");
            std::thread::sleep(Duration::from_millis(40));
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        for _ in 0..40 {
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                s.write_all(
                    format!(
                        "GET {pq} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .unwrap();
                let mut raw = Vec::new();
                s.read_to_end(&mut raw).unwrap();
                let txt = String::from_utf8_lossy(&raw);
                let end = txt.find("\r\n\r\n").unwrap();
                let hdr = &txt[..end];
                let status = hdr.split_whitespace().nth(1).unwrap().parse().unwrap();
                let body = if hdr
                    .to_ascii_lowercase()
                    .contains("transfer-encoding: chunked")
                {
                    let (mut out, mut rest) = (Vec::new(), &raw[end + 4..]);
                    while let Some(le) = rest.windows(2).position(|w| w == b"\r\n") {
                        let sz = usize::from_str_radix(
                            String::from_utf8_lossy(&rest[..le])
                                .split(';')
                                .next()
                                .unwrap_or("")
                                .trim(),
                            16,
                        )
                        .unwrap_or(0);
                        rest = &rest[le + 2..];
                        if sz == 0 {
                            break;
                        }
                        out.extend_from_slice(&rest[..sz.min(rest.len())]);
                        rest = rest.get(sz + 2..).unwrap_or(&[]);
                    }
                    String::from_utf8_lossy(&out).into_owned()
                } else {
                    String::from_utf8_lossy(&raw[end + 4..]).into_owned()
                };
                return (status, body);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("GET {pq} failed")
    }
}
impl Drop for ServeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn scenarios_1_5_7_happy_rollup_and_thin_control_plane_verification() {
    let env = TruthE2eEnv::new("s1_5_7");
    let (t_rel, _, c_rel) = env.execute_candidate_and_gate(
        "w-rel",
        "cap-dual-arch-release-pipeline",
        "scripts/release-spawn.sh",
        "#!/usr/bin/env bash\necho ok\n",
        GateSigningMode::Valid,
        false,
    );
    assert_eq!(
        (
            env.task_land(t_rel).status.code(),
            source_main_oid(&env.source_git)
        ),
        (Some(0), c_rel.clone())
    );
    assert_eq!(
        feature_row(&env.fetch_api(false), "cap-dual-arch-release-pipeline")["single_truth"]["unverified_dependencies"],
        json!(["cap-workspace-toolchain"])
    );

    let (t_tool, _, c_tool) = env.execute_candidate_and_gate(
        "w-tool",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# ok\n",
        GateSigningMode::Valid,
        true,
    );
    assert_eq!(
        json_out(&env.verify_chain_stdin(&env.export_chain(t_tool).stdout))["ok"],
        true
    );
    assert_eq!(
        (
            env.task_land(t_tool).status.code(),
            source_main_oid(&env.source_git)
        ),
        (Some(0), c_tool.clone())
    );

    let full = env.fetch_api(false);
    for (cap, sha) in [
        ("cap-workspace-toolchain", &c_tool),
        ("cap-dual-arch-release-pipeline", &c_rel),
    ] {
        let st = &feature_row(&full, cap)["single_truth"];
        assert_eq!(
            (&st["kind"], &st["commit"]),
            (&json!("verified"), &json!(sha))
        );
        assert!(st["proof_hash"].as_str().unwrap().starts_with("sha256:"));
    }

    let (dig, saved) = env.store.get_chain_bundle(t_tool).unwrap().unwrap();
    assert_eq!(
        feature_row(&env.fetch_api(true), "cap-workspace-toolchain")["single_truth"]["kind"],
        "verified"
    );

    let mut tampered = saved.clone();
    tampered["links"][0]["attestation"]["signature"] = json!("A".repeat(86));
    env.store
        .save_chain_bundle(t_tool, &dig, &tampered)
        .unwrap();
    let bad = env.truth(true, "cap-workspace-toolchain");
    assert!(
        bad["kind"] == "unproven"
            && bad["reason"]
                .as_str()
                .unwrap()
                .contains("verify_chain refused")
    );

    env.store.save_chain_bundle(t_tool, &dig, &saved).unwrap();
    let dep = env.deploy(&c_tool);
    let live = env.truth(true, "cap-workspace-toolchain");
    assert_eq!(
        (&live["kind"], &live["deploy_event"]),
        (&json!("live"), &json!(dep))
    );

    env.store
        .save_chain_bundle(t_tool, &dig, &tampered)
        .unwrap();
    let drift = env.truth(true, "cap-workspace-toolchain");
    assert_eq!(
        (&drift["kind"], &drift["deploy_event"]),
        (&json!("unverified_live_drift"), &json!(dep))
    );
}

#[test]
fn scenarios_2_3_negative_undefined_and_out_of_lease_enforcement() {
    let env = TruthE2eEnv::new("s2_3");
    let synth = synth_undef_registry(&env.base_dir, "undef.json");
    let (ms, cas, ss) = (env.mission_id.to_string(), pstr(&env.cas_dir), pstr(&synth));
    let out = env.run_spawn(
        &[
            "task",
            "assign",
            "--mission",
            &ms,
            "--kind",
            "ephemeral",
            "--worker",
            "w",
            "--feature",
            "cap-undef",
            "--cas-dir",
            &cas,
            "--again",
            "--registry",
            &ss,
        ],
        None,
        &[],
    );
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("undefined feature")
    );

    let (t_oob, base, _) = env.execute_candidate_and_gate(
        "w-oob",
        "cap-workspace-toolchain",
        "crates/other/outside.rs",
        "pub fn outside() -> i32 { 9 }\n",
        GateSigningMode::Valid,
        false,
    );
    assert!(!env.task_land(t_oob).status.success() && source_main_oid(&env.source_git) == base);
    let vj = json_out(&env.verify_chain_stdin(&env.export_chain(t_oob).stdout));
    assert!(
        vj["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "touched_outside_scope")
    );
}

#[test]
fn scenario_4_negative_signatures_and_unverified_live_drift() {
    let env_s4 = TruthE2eEnv::new("s4_sigs");
    let b4 = source_main_oid(&env_s4.source_git);
    let (t_no, _) = env_s4.assign_feature_ok("w-no", "cap-workspace-toolchain", false);
    let c_no = env_s4.produce_commit(t_no, "clippy.toml", "msrv = \"1.95\"\n# no\n");
    env_s4.deliver_and_seal_handoff(t_no, &c_no, "clippy.toml");
    assert!(
        String::from_utf8_lossy(&env_s4.task_land(t_no).stderr)
            .contains("missing_independent_verification")
    );
    env_s4.store.task_cancel(t_no).unwrap();

    let rogue = SigningKey::from_seed(&[99u8; 32]).unwrap();
    let (t_rogue, _, _) = env_s4.execute_candidate_and_gate(
        "w-rogue",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# r\n",
        GateSigningMode::UntrustedKey(&rogue),
        false,
    );
    let r_err = String::from_utf8_lossy(&env_s4.task_land(t_rogue).stderr).into_owned();
    assert!(
        (r_err.contains("invalid_attestation_signature")
            || r_err.contains("untrusted_attestation_signer"))
            && source_main_oid(&env_s4.source_git) == b4
    );

    let env_bad = TruthE2eEnv::new("s4_bad");
    let b_bad = source_main_oid(&env_bad.source_git);
    let (t_bad, _, c_bad) = env_bad.execute_candidate_and_gate(
        "w-bad",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# bad\n",
        GateSigningMode::TamperedDummy,
        false,
    );
    assert!(
        String::from_utf8_lossy(&env_bad.task_land(t_bad).stderr)
            .contains("invalid_attestation_signature")
            && source_main_oid(&env_bad.source_git) == b_bad
    );
    env_bad
        .store
        .integrator_record(&json!({"type": "task.landed", "id": t_bad, "from": b_bad, "to": c_bad}))
        .unwrap();
    let src_s = pstr(&env_bad.source_git);
    let req = env_bad
        .store
        .source_push_request(
            &src_s,
            &c_bad,
            &format!("refs/spawn-owner/{c_bad}"),
            &spawn_postgres::PushRequest::default(),
        )
        .unwrap();
    env_bad.store.integrator_record(&json!({"type": "source.moved", "source": src_s, "from": b_bad, "to": c_bad, "request": req, "by": "human"})).unwrap();
    let dep = env_bad.deploy(&c_bad);
    let api = env_bad.fetch_api(false);
    let drift = &feature_row(&api, "cap-workspace-toolchain")["single_truth"];
    assert_eq!(
        (
            &drift["kind"],
            &drift["deploy_event"],
            &api["missions"][0]["graph"]["single_truth_counts"]["unverified_live_drift"]
        ),
        (&json!("unverified_live_drift"), &json!(dep), &json!(1))
    );
}

#[test]
fn scenario_6_abort_landing_respects_advisory_lock_and_releases_leases() {
    let env = TruthE2eEnv::new("s6_abort");
    let (tid, base, _) = env.execute_candidate_and_gate(
        "w-ab",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# ab\n",
        GateSigningMode::Valid,
        false,
    );
    let src_s = pstr(&env.source_git);
    let lock = env.store.source_hold_lock(&src_s).unwrap();
    let hid = env
        .store
        .source_hold(&src_s, &base, 60, Some("abort test"))
        .unwrap()["hold"]
        .as_i64()
        .unwrap();
    drop(lock);
    assert!(env.store.task_held(tid, hid, &src_s).unwrap().is_some());

    let mut c = env.admin();
    c.batch_execute("select pg_advisory_lock(1399957337)")
        .unwrap();
    let ts = tid.to_string();
    let abort = ["task", "abort-landing", "--id", &ts, "--reason", "op"];
    assert!(!env.run_spawn(&abort, None, &[]).status.success());
    let _: bool = c
        .query_one("select pg_advisory_unlock(1399957337)", &[])
        .unwrap()
        .get(0);
    assert_eq!(
        json_out(&env.run_spawn(&abort, None, &[]))["aborted_landing"],
        true
    );
    let leases: i64 = c
        .query_one("select count(*) from coord_leases where task = $1", &[&tid])
        .unwrap()
        .get(0);
    let aborts: i32 = c
        .query_one(
            "select gate_aborts from mission_missions where id = $1",
            &[&env.mission_id],
        )
        .unwrap()
        .get(0);
    assert_eq!((leases, aborts), (0, 0));
    assert_ne!(
        env.assign_feature_ok("w-after", "cap-workspace-toolchain", false)
            .0,
        tid
    );
}

#[test]
fn external_main_auto_hydration_and_unmarked_cas_fail_closed() {
    let e2 = TruthE2eEnv::new("ext_hyd");
    let snap_1 = e2
        .store
        .get_snapshot_by_oid(&source_main_oid(&e2.source_git))
        .unwrap()
        .unwrap();
    let c2 = e2.push_main("ext-c2", "README-ext.md", "v2\n");
    assert!(e2.store.get_snapshot_by_oid(&c2).unwrap().is_none());
    let reg = pstr(&repo_root().join("docs/feature-map/registry.json"));
    let ms = e2.mission_id.to_string();
    let min_assign = |cas: &Path, w: &str, feat: &str| {
        Command::new(SPAWN_BIN)
            .args([
                "task",
                "assign",
                "--mission",
                &ms,
                "--kind",
                "ephemeral",
                "--worker",
                w,
                "--feature",
                feat,
                "--registry",
                &reg,
                "--cas-dir",
                &pstr(cas),
                "--brief",
                "b",
            ])
            .current_dir(&e2.base_dir)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("SPAWN_DATABASE_URL", &e2.db_url)
            .output()
            .unwrap()
    };
    let a1 = min_assign(&e2.cas_dir, "w-e1", "cap-workspace-toolchain");
    assert!(
        a1.status.success(),
        "{}",
        String::from_utf8_lossy(&a1.stderr)
    );
    let t1 = json_out(&a1)["task"].as_i64().unwrap();
    assert_eq!(
        e2.store.get_snapshot_by_oid(&c2).unwrap().unwrap().parents,
        vec![snap_1.id]
    );

    let cand = e2.produce_commit(t1, "clippy.toml", "msrv = \"1.95\"\n# h\n");
    let hd = e2.deliver_and_seal_handoff(t1, &cand, "clippy.toml");
    e2.record_gate_verdict(t1, &c2, &cand, hd, GateSigningMode::Valid);
    assert!(
        e2.verify_chain_stdin(&e2.export_chain(t1).stdout)
            .status
            .success()
    );

    let c3 = e2.push_main("ext-c3", "README-ext.md", "v3\n");
    let unmarked = e2.base_dir.join("unmarked-cas");
    fs::create_dir_all(&unmarked).unwrap();
    assert!(
        !min_assign(&unmarked, "w-fail", "cap-project-documentation")
            .status
            .success()
    );
    assert!(e2.store.get_snapshot_by_oid(&c3).unwrap().is_none());
}

#[test]
fn scenarios_8_9b_fork_reconvergence_and_warm_thin_cache_invalidation() {
    let env = TruthE2eEnv::new("s8_9b");
    let s0 = source_main_oid(&env.source_git);
    let (pid, c1, c2, pdig) = env.setup_forked_pair("s8");
    let mut adm = env.admin();
    assert_eq!(
        adm.query_one("select state from mission_tasks where id = $1", &[&pid])
            .unwrap()
            .get::<_, String>(0),
        "cancelled"
    );
    assert_eq!(
        adm.query_one("select count(*) from coord_leases where task = $1", &[&pid])
            .unwrap()
            .get::<_, i64>(0),
        0
    );

    let (s1, s2) = env.land_fork_out_of_order(c1, c2, &s0);
    for thin in [false, true] {
        let api = env.fetch_api(thin);
        assert_eq!(
            (
                &feature_row(&api, "cap-workspace-toolchain")["single_truth"]["kind"],
                &feature_row(&api, "cap-dual-arch-release-pipeline")["single_truth"]["commit"]
            ),
            (&json!("verified"), &json!(s2))
        );
    }
    let dep = env.deploy(&s2);
    let mut thin_srv = env.serve(true);
    for _ in 0..2 {
        let api = env.fetch(&mut thin_srv);
        assert_eq!(
            (
                &feature_row(&api, "cap-workspace-toolchain")["single_truth"]["kind"],
                &feature_row(&api, "cap-dual-arch-release-pipeline")["single_truth"]["deploy_event"]
            ),
            (&json!("live"), &json!(dep))
        );
    }

    let sr = adm.query_one("select parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge, at_ms from coord_splits where parent_contract = $1", &[&pdig]).unwrap();
    adm.execute(
        "delete from coord_splits where parent_contract = $1",
        &[&pdig],
    )
    .unwrap();
    assert_eq!(
        feature_row(&env.fetch(&mut thin_srv), "cap-dual-arch-release-pipeline")["single_truth"]["kind"],
        "unverified_live_drift"
    );
    adm.execute("insert into coord_splits (parent_contract, parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge, at_ms) values ($1,$2,$3,$4,$5,$6,$7,$8,$9)", &[&pdig, &sr.get::<_, i64>(0), &sr.get::<_, i64>(1), &sr.get::<_, i32>(2), &sr.get::<_, i64>(3), &sr.get::<_, Vec<String>>(4), &sr.get::<_, Vec<i64>>(5), &sr.get::<_, Value>(6), &sr.get::<_, i64>(7)]).unwrap();
    assert_eq!(
        feature_row(&env.fetch(&mut thin_srv), "cap-dual-arch-release-pipeline")["single_truth"]["kind"],
        "live"
    );

    let (cdig, mut cb) = env.store.get_chain_bundle(c1).unwrap().unwrap();
    cb["links"][0]["attestation"]["signature"] = json!("B".repeat(86));
    env.store.save_chain_bundle(c1, &cdig, &cb).unwrap();
    let tamp = env.fetch(&mut thin_srv);
    assert_eq!(
        (
            &feature_row(&tamp, "cap-workspace-toolchain")["single_truth"]["kind"],
            &feature_row(&tamp, "cap-dual-arch-release-pipeline")["single_truth"]["kind"]
        ),
        (&json!("verified"), &json!("unverified_live_drift"))
    );
    assert_eq!(s1.len(), 40);
}

#[test]
fn scenario_9a_unverified_gap_commits_fail_closed_on_full_and_thin() {
    for (tag, as_task, needle) in [
        ("s9a_task", true, "broken horizontal continuity"),
        ("s9a_oob", false, "broken_chain_link"),
    ] {
        let env = TruthE2eEnv::new(tag);
        let s0 = source_main_oid(&env.source_git);
        let (_, c1, c2, _) = env.setup_forked_pair(tag);
        let h1 = env.produce_commit_at(
            c1,
            Some(&s0),
            "scripts/release-spawn.sh",
            "#!/usr/bin/env bash\necho g\n",
            "c1",
        );
        let hd1 = env.deliver_and_seal_handoff(c1, &h1, "scripts/release-spawn.sh");
        let s1 =
            env.produce_commit_at(c2, Some(&s0), "clippy.toml", "msrv = \"1.95\"\n# g\n", "c2");
        let hd2 = env.deliver_and_seal_handoff(c2, &s1, "clippy.toml");
        env.record_gate_verdict(c2, &s0, &s1, hd2, GateSigningMode::Valid);
        env.land_direct(c2, &s0, &s1);

        let sx = env.push_main(
            "gap",
            "crates/other/outside.rs",
            "pub fn outside() -> i32 { 77 }\n",
        );
        env.import_d6("gap");
        if as_task {
            let gid = env
                .store
                .task_assign(env.mission_id, "ephemeral", "w-gap", "gap", "default")
                .unwrap();
            env.store.task_delivered(gid, 1).unwrap();
            assert!(env.store.task_reported(gid, "done").unwrap());
            env.store.integrator_record(&json!({"type": "task.gated", "id": gid, "verdict": "accepted", "revision": 0, "base": s1, "candidate": sx, "log": "ok"})).unwrap();
            env.store
                .integrator_record(&json!({"type": "task.landed", "id": gid, "from": s1, "to": sx}))
                .unwrap();
        }
        let s2 = env.merge(c1, &sx, &h1, "after-gap");
        env.sign_and_record_gate(c1, (&sx, &h1, &s2), hd1, true, GateSigningMode::Valid);
        let cb: ChainBundle = serde_json::from_slice(&env.export_chain(c1).stdout).unwrap();
        env.land_merged(c1, &sx, &s2, &cb, 0);

        for thin in [false, true] {
            let brk = env.truth(thin, "cap-dual-arch-release-pipeline");
            assert!(
                brk["kind"] == "unproven" && brk["reason"].as_str().unwrap().contains(needle),
                "{brk}"
            );
        }
        let dep = env.deploy(&s2);
        let dr = env.truth(true, "cap-dual-arch-release-pipeline");
        assert_eq!(
            (&dr["kind"], &dr["deploy_event"]),
            (&json!("unverified_live_drift"), &json!(dep))
        );
    }
}

#[test]
fn scenario_9c_axiom2_negative_enforcement() {
    let env = TruthE2eEnv::new("s9c");
    let pid = env.assign_parent("w-ax2", &json!([{"path": {"dir": "scripts"}, "mode": "exclusive"}, {"path": {"file": "clippy.toml"}, "mode": "exclusive"}]));
    let inv = json!([{"type": "leases_respected"}, {"type": "no_build_time_code"}]);
    let acc = json!([{"type": "check", "name": "clippy"}]);
    for (tag, spec) in [
        (
            "overlap",
            json!({"parent_budget": 100, "children": [{"goal": "a", "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 50}, {"goal": "b", "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 50}]}),
        ),
        (
            "budget",
            json!({"parent_budget": 100, "children": [{"goal": "a", "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 60}, {"goal": "b", "leases": [{"path": {"dir": "scripts"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 50}]}),
        ),
        (
            "weak",
            json!({"parent_budget": 100, "children": [{"goal": "a", "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}], "invariants": [{"type": "leases_respected"}], "acceptance": acc, "budget": 100}]}),
        ),
    ] {
        assert!(
            !env.split(pid, &spec, tag).status.success(),
            "{tag} must fail"
        );
    }
    let d1 = json_out(&env.split(pid, &json!({"parent_budget": 100, "children": [{"goal": "s", "leases": [{"path": {"dir": "scripts"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 60}, {"goal": "c", "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 40}]}), "d1"))["children"][0]["task"].as_i64().unwrap();
    let d2 = json_out(&env.split(d1, &json!({"children": [{"goal": "r", "leases": [{"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 30}, {"goal": "m", "leases": [{"path": {"file": "scripts/fleet-build-manifest.sh"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 30}]}), "d2"))["children"][0]["task"].as_i64().unwrap();
    let d3 = env.split(d2, &json!({"children": [{"goal": "too-deep", "leases": [{"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}], "invariants": inv, "acceptance": acc, "budget": 10}]}), "d3");
    assert!(
        !d3.status.success()
            && String::from_utf8_lossy(&d3.stderr).contains("fission depth limit exceeded")
    );
}

#[test]
fn scenario_10_integrate_fanout_defined_and_undefined_features() {
    let run_int = |tag: &str, obj: Value, reg: &Path| {
        let e = TruthE2eEnv::new(tag);
        e.store
            .resident_propose_in("rsi", "Obj", Some("workers"))
            .unwrap();
        e.store.resident_approve("rsi").unwrap();
        let sc = e.base_dir.join("scenarios");
        fs::create_dir_all(&sc).unwrap();
        for c in ["check-clippy.sh", "check-tests.sh"] {
            fs::write(sc.join(c), "#!/bin/sh\n").unwrap();
        }
        fs::write(e.base_dir.join("backlog/001.json"), obj.to_string()).unwrap();
        e.store.mission_configure(e.mission_id, Some(&pstr(&sc)), "gate", None, Some(&json!({"backlog": pstr(&e.base_dir.join("backlog")), "resident": "rsi", "workers": 4})), &[]).unwrap();
        let gate = e.base_dir.join("gate.sh");
        fs::write(&gate, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        let (ws, gs, rs) = (pstr(&e.ws_root), pstr(&gate), pstr(reg));
        let out = e.run_spawn(
            &["integrate", "--once", "--root", &ws],
            None,
            &[
                ("SPAWN_GATE", &gs),
                ("SPAWN_INTEGRATE_WARM", "0"),
                ("SPAWN_FEATURE_SYNC", "0"),
                ("SPAWN_FEATURE_REGISTRY", &rs),
            ],
        );
        (e, out)
    };
    let (e_ok, out_ok) = run_int(
        "s10_def",
        json!({"id": 1, "title": "T", "prompt": "p", "feature": "cap-workspace-toolchain"}),
        &repo_root().join("docs/feature-map/registry.json"),
    );
    assert!(
        out_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let tid: i64 = e_ok
        .admin()
        .query_one(
            "select id from mission_tasks where mission_id = $1",
            &[&e_ok.mission_id],
        )
        .unwrap()
        .get(0);
    let held = e_ok.store.task_contract_held(tid).unwrap().unwrap();
    assert_eq!(
        held.contract.acceptance.as_slice(),
        [Acceptance::Check {
            name: Text::new("clippy").unwrap()
        }]
    );
    assert!(
        held.contract
            .invariants
            .contains(&Invariant::NoBuildTimeCode {})
    );
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("clippy.toml").unwrap()),
        mode: LeaseMode::Exclusive
    }));

    let synth = synth_undef_registry(&e_ok.base_dir, "synth-undef.json");
    let (e_bad, out_bad) = run_int(
        "s10_undef",
        json!({"id": 1, "title": "U", "prompt": "p", "feature": "cap-undef"}),
        &synth,
    );
    assert!(String::from_utf8_lossy(&out_bad.stderr).contains("undefined feature"));
    assert_eq!(
        e_bad
            .admin()
            .query_one(
                "select count(*) from mission_tasks where mission_id = $1",
                &[&e_bad.mission_id]
            )
            .unwrap()
            .get::<_, i64>(0),
        0
    );
}

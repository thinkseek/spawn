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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_cas::{Digest, GcFenceBinding, GitOid, Store};
use spawn_core::coord::{
    AttestationKind, AttestationStatement, BaseRef, Canonical, ChainBundle, HandoffPacket, Outcome,
    RepoPath, ResultMerge, Sha256, Text, attestation_statement_bytes, merkle_changes_digest,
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
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spawn-w2-e2e-{tag}-{}-{nanos:x}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn schema_url(schema: &TestSchema) -> String {
    let base = schema.url();
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}options=-csearch_path%3D{}", schema.name())
}

fn repo_root() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::canonicalize(&p).unwrap_or(p)
}

fn registry_path() -> PathBuf {
    repo_root().join("docs/feature-map/registry.json")
}

fn git_cmd(args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .args(args)
        .env("GIT_AUTHOR_NAME", "w2-e2e")
        .env("GIT_AUTHOR_EMAIL", "w2-e2e@example.invalid")
        .env("GIT_COMMITTER_NAME", "w2-e2e")
        .env("GIT_COMMITTER_EMAIL", "w2-e2e@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed (code={:?}):\nstdout: {}\nstderr: {}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, message: &str) -> String {
    let repo_str = repo.to_string_lossy();
    git_cmd(&["-C", &repo_str, "add", "-A"]);
    git_cmd(&[
        "-C",
        &repo_str,
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        message,
    ]);
    git_cmd(&["-C", &repo_str, "rev-parse", "HEAD"])
}

fn source_main_oid(source_git: &Path) -> String {
    let s = source_git.to_string_lossy();
    git_cmd(&["--git-dir", &s, "rev-parse", "refs/heads/main"])
}

struct TestPgRefLedger(Arc<PostgresStore>);

impl TestPgRefLedger {
    const fn to_pg_kind(kind: D6RefKind) -> RefKind {
        match kind {
            D6RefKind::Main => RefKind::Main,
            D6RefKind::Branch => RefKind::Branch,
            D6RefKind::Wip => RefKind::Wip,
            D6RefKind::Tag => RefKind::Tag,
        }
    }

    const fn from_pg_kind(kind: RefKind) -> D6RefKind {
        match kind {
            RefKind::Main => D6RefKind::Main,
            RefKind::Branch => D6RefKind::Branch,
            RefKind::Wip => D6RefKind::Wip,
            RefKind::Tag => D6RefKind::Tag,
        }
    }

    fn parse_row(r: SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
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
}

impl RefLedger for TestPgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let p: Vec<String> = parents.iter().map(Digest::to_string).collect();
        let canonical = self
            .0
            .record_snapshot(
                &id.to_string(),
                &git_oid.to_hex(),
                &tree.to_string(),
                &p,
                project,
                created_at_ms,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        Ok(Digest::parse(&canonical)?)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot(&id.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .map(Self::parse_row)
            .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .map(Self::parse_row)
            .transpose()
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let ids: Vec<String> = ids.iter().map(Digest::to_string).collect();
        self.0
            .snapshots_by_ids(&ids)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|r| {
                let snap = Self::parse_row(r)?;
                Ok((snap.id.clone(), snap))
            })
            .collect()
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.0
            .snapshot_reaches(&roots, &target.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.0
            .reachable_snapshots(&roots)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|id| Digest::parse(&id).map_err(|e| D6StoreError::Ledger(e.to_string())))
            .collect()
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.0
            .reachable_snapshot_rows(&roots)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|r| {
                let snap = Self::parse_row(r)?;
                Ok((snap.id.clone(), snap))
            })
            .collect()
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
        let exp = expected.map(Digest::to_string);
        let new_s = new_snapshot.to_string();
        let seq = self
            .0
            .cas_ref(
                project,
                name,
                Self::to_pg_kind(kind),
                exp.as_deref(),
                &new_s,
                reason,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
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
        let exp = expected_base.map(Digest::to_string);
        let new_s = new_snapshot.to_string();
        let seq = self
            .0
            .land_main_ref(project, name, exp.as_deref(), &new_s, task_id, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.0
            .list_refs(project)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: Self::from_pg_kind(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0
            .list_d6_projects()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        let retired = self
            .0
            .retire_project_refs(project, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        usize::try_from(retired)
            .map_err(|_| D6StoreError::Ledger(format!("negative retired ref count: {retired}")))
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

fn init_bare_source_repo(base_dir: &Path) -> PathBuf {
    let seed = base_dir.join("seed");
    fs::create_dir_all(&seed).expect("seed");
    let seed_str = seed.to_string_lossy().to_string();
    git_cmd(&["init", "-q", "--initial-branch=main", &seed_str]);
    let initial_files = [
        (".github/workflows/docs-check.yml", "name: docs\n"),
        (".gitignore", "/target\n"),
        ("Cargo.lock", "# lock v1\n"),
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
    ];
    for (rel, body) in initial_files {
        let p = seed.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&p, body).expect("write seed file");
    }
    commit_all(&seed, "w2 e2e base");

    let source_git = base_dir.join("source.git");
    let source_str = source_git.to_string_lossy().to_string();
    git_cmd(&["clone", "-q", "--bare", &seed_str, &source_str]);
    source_git
}

fn write_trust_anchors(base_dir: &Path) -> (PathBuf, SigningKey, &'static str, Sha256) {
    let gate_key = SigningKey::from_seed(&[71u8; 32]).expect("gate key");
    let verifier = "gate-w2-e2e";
    let verifier_digest = Sha256::of(b"w2-gate-runner-v1");
    let anchors_path = base_dir.join("trust-anchors.json");
    fs::write(
        &anchors_path,
        serde_json::to_vec_pretty(&json!({
            "gate_keys": { verifier: gate_key.public_key().to_b64u() },
            "gate_verifier_digests": { verifier: [verifier_digest.to_string()] },
            "review_keys": {},
            "producer_keys": {},
        }))
        .expect("anchors json"),
    )
    .expect("write trust anchors");
    (anchors_path, gate_key, verifier, verifier_digest)
}

impl TruthE2eEnv {
    fn new(tag: &str) -> Self {
        let scratch = ScratchDir::new(tag);
        let schema = TestSchema::new(tag);
        let db_url = schema_url(&schema);
        let store = Arc::new(
            PostgresStore::connect_in_schema_with_options(
                schema.url(),
                &schema,
                &test_connect_options(),
            )
            .expect("connect schema"),
        );

        let base_dir = scratch.0.clone();
        let ws_root = base_dir.join("ws");
        let cas_dir = ws_root.join(".d6/cas");
        fs::create_dir_all(&cas_dir).expect("cas dir");
        Store::open(&cas_dir).expect("init cas");
        let cas_merkle = CasMerkleStore::open(&cas_dir).expect("open merkle cas");
        let ident = store.database_identity().expect("db identity");
        bind_store_gc_fence(
            &cas_merkle,
            &GcFenceBinding {
                db_system_id: ident.db_system_id,
                db_oid: ident.db_oid,
                schema_name: ident.schema_name,
            },
        )
        .expect("bind gc fence");

        let source_git = init_bare_source_repo(&base_dir);
        let source_str = source_git.to_string_lossy().to_string();
        let ledger = TestPgRefLedger(Arc::clone(&store));
        GitBorderAdapter::new()
            .import_bare_repo(
                &cas_merkle,
                &ledger,
                "w2-e2e-snapshots",
                &source_git,
                "w2-base",
            )
            .expect("import base to D6");

        let backlog = base_dir.join("backlog");
        fs::create_dir_all(&backlog).expect("backlog");
        let reg = registry_path();
        let mission_id = store
            .mission_add("Wave 2 Single Truth E2E", &json!([source_str]), "human")
            .expect("mission_add");
        store
            .mission_configure(
                mission_id,
                Some("/bin/true"),
                "gate",
                None,
                Some(&json!({
                    "backlog": backlog.to_string_lossy(),
                    "resident": "rsi",
                    "features": reg.to_string_lossy(),
                })),
                &[],
            )
            .expect("mission_configure");

        let (anchors_path, gate_key, verifier, verifier_digest) = write_trust_anchors(&base_dir);

        Self {
            _scratch: scratch,
            _schema: schema,
            db_url,
            store,
            base_dir,
            ws_root,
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

    fn run_spawn_in(&self, cwd: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        let path_env = std::env::var("PATH").unwrap_or_default();
        let mut cmd = Command::new(SPAWN_BIN);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", path_env)
            .env("SPAWN_DATABASE_URL", &self.db_url)
            .env("SPAWN_WORKSPACE_ROOT", &self.ws_root)
            .env("SPAWN_D6_CAS_DIR", &self.cas_dir)
            .env("SPAWN_TRUST_ANCHORS_FILE", &self.anchors_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(bytes) = stdin_bytes {
            cmd.stdin(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn binary");
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(bytes)
                .expect("write stdin");
            child.wait_with_output().expect("wait output")
        } else {
            cmd.stdin(Stdio::null());
            cmd.output().expect("run spawn")
        }
    }

    fn run_spawn(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        self.run_spawn_in(&self.base_dir, args, stdin_bytes)
    }

    fn assign_feature(&self, worker: &str, feature: &str, use_default_registry: bool) -> Output {
        let mission_str = self.mission_id.to_string();
        let cas_str = self.cas_dir.to_string_lossy().to_string();
        let reg_str = registry_path().to_string_lossy().to_string();
        let mut args = vec![
            "task",
            "assign",
            "--mission",
            &mission_str,
            "--kind",
            "ephemeral",
            "--worker",
            worker,
            "--feature",
            feature,
            "--cas-dir",
            &cas_str,
            "--again",
        ];
        if !use_default_registry {
            args.extend(["--registry", &reg_str]);
        }
        let cwd = if use_default_registry {
            repo_root()
        } else {
            self.base_dir.clone()
        };
        self.run_spawn_in(&cwd, &args, None)
    }

    fn assign_feature_ok(
        &self,
        worker: &str,
        feature: &str,
        use_default_registry: bool,
    ) -> (i64, Value) {
        let out = self.assign_feature(worker, feature, use_default_registry);
        assert!(
            out.status.success(),
            "assign --feature {feature} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).expect("assign json");
        assert_eq!(body["feature"], feature);
        let task_id = body["task"].as_i64().expect("task id");
        (task_id, body)
    }

    fn task_agent_id(&self, task_id: i64) -> String {
        let board = self.store.mission_board(50).expect("mission_board");
        board["missions"]
            .as_array()
            .expect("missions")
            .iter()
            .find(|m| m["id"] == self.mission_id)
            .expect("mission")["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .find(|t| t["id"] == task_id)
            .and_then(|t| t["agent_id"].as_str())
            .map_or_else(
                || panic!("missing agent_id for task {task_id}"),
                str::to_string,
            )
    }

    fn produce_commit(&self, task_id: i64, rel_file: &str, content: &str) -> String {
        let agent_id = self.task_agent_id(task_id);
        let clone_dir = self.base_dir.join(format!("work-t{task_id}-{agent_id}"));
        let source_str = self.source_git.to_string_lossy().to_string();
        let clone_str = clone_dir.to_string_lossy().to_string();
        git_cmd(&["clone", "-q", &source_str, &clone_str]);
        let target = clone_dir.join(rel_file);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&target, content).expect("write commit edit");
        let sha = commit_all(&clone_dir, &format!("{agent_id} edits {rel_file}"));
        git_cmd(&[
            "-C",
            &clone_str,
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/spawn/tasks/{task_id}/head"),
            &format!("HEAD:refs/heads/spawn/{agent_id}"),
        ]);
        GitBorderAdapter::new()
            .import_bare_repo(
                &self.cas_merkle,
                &self.ledger,
                "w2-e2e-snapshots",
                &self.source_git,
                &format!("candidate-{agent_id}"),
            )
            .expect("import candidate to D6");
        sha
    }

    fn deliver_and_seal_handoff(&self, task_id: i64, cand_sha: &str, rel_file: &str) -> Sha256 {
        self.store.task_delivered(task_id, 1).expect("delivered");
        let held = self
            .store
            .task_contract_held(task_id)
            .expect("held query")
            .expect("held contract");
        let handoff = HandoffPacket {
            task: task_id,
            contract: held.digest,
            commit: CommitId::new(cand_sha).expect("commit id"),
            outcome: Outcome::Done {},
            summary: Text::new(format!("completed {rel_file}")).expect("summary"),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::from([RepoPath::new(rel_file).expect("repo path")]),
            open: Vec::new(),
        };
        let digest = handoff.digest().expect("handoff digest");
        assert!(
            self.store
                .task_reported_handoff(&handoff)
                .expect("seal handoff")
        );
        digest
    }

    fn export_chain(&self, task_id: i64) -> Output {
        let id_str = task_id.to_string();
        let cas_str = self.cas_dir.to_string_lossy().to_string();
        self.run_spawn(
            &[
                "context",
                "export-chain",
                "--tasks",
                &id_str,
                "--cas-dir",
                &cas_str,
            ],
            None,
        )
    }

    fn verify_chain_stdin(&self, bundle_json: &[u8]) -> Output {
        let anchors_str = self.anchors_path.to_string_lossy().to_string();
        self.run_spawn(
            &[
                "context",
                "verify-chain",
                "--trust-anchors",
                &anchors_str,
                "-",
            ],
            Some(bundle_json),
        )
    }

    fn record_gate_verdict(
        &self,
        task_id: i64,
        base_sha: &str,
        cand_sha: &str,
        handoff_digest: Sha256,
        signing_mode: GateSigningMode<'_>,
    ) {
        let agent = self.task_agent_id(task_id);
        let held = self
            .store
            .task_contract_held(task_id)
            .expect("held query")
            .expect("held contract");
        let export_out = self.export_chain(task_id);
        assert!(
            export_out.status.success(),
            "pre-gate export-chain failed: {}",
            String::from_utf8_lossy(&export_out.stderr)
        );
        let bundle: ChainBundle = serde_json::from_slice(&export_out.stdout).expect("parse bundle");
        let link = &bundle.links.as_slice()[0];
        let cand_snap = self
            .store
            .get_snapshot_by_oid(cand_sha)
            .expect("snap q")
            .expect("cand snap")
            .id
            .parse::<Sha256>()
            .expect("cand snap sha");

        let pre_sig = json!({
            "type": "task.gated",
            "id": task_id,
            "verdict": "accepted",
            "revision": 0,
            "base": base_sha,
            "candidate": cand_sha,
            "handoff_commit": cand_sha,
            "handoff_digest": handoff_digest.to_string(),
            "verifier": self.verifier,
            "verifier_digest": self.verifier_digest.to_string(),
            "log": "all checks ok",
        });
        let ev_digest =
            evidence_record_digest("task.gated", &pre_sig).expect("evidence record digest");

        let sig = match signing_mode {
            GateSigningMode::Valid => sign_with_key(
                &self.gate_key,
                self.verifier,
                self.verifier_digest,
                ev_digest,
                held.digest,
                handoff_digest,
                &agent,
                cand_sha,
                cand_snap,
                &held.contract.acceptance,
                &link.merkle_changes,
            ),
            GateSigningMode::TamperedDummy => "S".repeat(86),
            GateSigningMode::UntrustedKey(wrong_key) => sign_with_key(
                wrong_key,
                self.verifier,
                self.verifier_digest,
                ev_digest,
                held.digest,
                handoff_digest,
                &agent,
                cand_sha,
                cand_snap,
                &held.contract.acceptance,
                &link.merkle_changes,
            ),
        };
        let mut gated = pre_sig;
        gated["attestation_signature"] = json!(sig);
        self.store
            .integrator_record(&gated)
            .expect("record task.gated");
    }

    fn execute_candidate_and_gate(
        &self,
        worker: &str,
        feature: &str,
        rel_file: &str,
        content: &str,
        signing_mode: GateSigningMode<'_>,
        use_default_registry: bool,
    ) -> (i64, String, String) {
        let base_sha = source_main_oid(&self.source_git);
        let (task_id, assign_json) = self.assign_feature_ok(worker, feature, use_default_registry);
        assert_eq!(assign_json["contract"]["base"], base_sha);
        let cand_sha = self.produce_commit(task_id, rel_file, content);
        let handoff_digest = self.deliver_and_seal_handoff(task_id, &cand_sha, rel_file);
        self.record_gate_verdict(task_id, &base_sha, &cand_sha, handoff_digest, signing_mode);
        (task_id, base_sha, cand_sha)
    }

    fn task_land(&self, task_id: i64) -> Output {
        let id_str = task_id.to_string();
        let ws_str = self.ws_root.to_string_lossy().to_string();
        self.run_spawn(
            &[
                "task",
                "land",
                "--id",
                &id_str,
                "--ff-only",
                "--root",
                &ws_str,
            ],
            None,
        )
    }

    fn fetch_api_features(&self) -> Value {
        let mut srv = ServeProcess::start(
            &self.db_url,
            &self.ws_root,
            &self.cas_dir,
            &self.anchors_path,
            &self.base_dir,
        );
        self.fetch_api_features_from(&mut srv)
    }

    fn fetch_api_features_thin(&self, thin_ws_root: &Path) -> Value {
        let mut srv = ServeProcess::start_thin(
            &self.db_url,
            thin_ws_root,
            &self.anchors_path,
            &self.base_dir,
        );
        self.fetch_api_features_from(&mut srv)
    }

    fn fetch_api_features_from(&self, srv: &mut ServeProcess) -> Value {
        let reply = srv
            .get(&format!("/api/features?mission={}", self.mission_id))
            .expect("GET /api/features");
        assert_eq!(
            reply.status, 200,
            "GET /api/features status={} body={}",
            reply.status, reply.body
        );
        serde_json::from_str(&reply.body).expect("parse /api/features JSON")
    }
}

#[allow(clippy::too_many_arguments)]
fn sign_with_key(
    key: &SigningKey,
    verifier: &str,
    verifier_digest: Sha256,
    evidence_digest: Sha256,
    contract_digest: Sha256,
    handoff_digest: Sha256,
    producer: &str,
    cand_sha: &str,
    cand_snap: Sha256,
    acceptance: &spawn_core::coord::NonEmpty<Vec<spawn_core::coord::Acceptance>>,
    merkle_changes: &[spawn_core::coord::MerkleFileChange],
) -> String {
    let stmt = AttestationStatement {
        contract: contract_digest,
        handoff: handoff_digest,
        producer: Text::new(producer).expect("producer"),
        result: BaseRef {
            commit: CommitId::new(cand_sha).expect("commit"),
            snapshot: cand_snap,
        },
        result_merge: ResultMerge::Direct {},
        acceptance: acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(merkle_changes),
        signer: Text::new(verifier).expect("signer"),
        kind: AttestationKind::Gate {
            verifier_digest,
            evidence_digest,
        },
    };
    let bytes = attestation_statement_bytes(&stmt).expect("statement bytes");
    key.sign_b64u(&bytes)
}

fn feature_row<'a>(api_response: &'a Value, id: &str) -> &'a Value {
    api_response["missions"][0]["features"]
        .as_array()
        .expect("features array")
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("missing feature {id} in response"))
}

struct HttpReply {
    status: u16,
    body: String,
}

fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") {
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or(0);
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&rest[..size.min(rest.len())]);
        rest = if rest.len() >= size + 2 {
            &rest[size + 2..]
        } else {
            &[]
        };
    }
    out
}

fn parse_http_reply(raw: &[u8]) -> Result<HttpReply, String> {
    let text = String::from_utf8_lossy(raw);
    let header_end = text
        .find("\r\n\r\n")
        .ok_or_else(|| format!("missing header/body separator ({} bytes)", raw.len()))?;
    let headers = &text[..header_end];
    let status_line = headers
        .split("\r\n")
        .next()
        .ok_or_else(|| "missing status line".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line: {status_line:?}"))?;
    let chunked = headers.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    let raw_body = &raw[header_end + 4..];
    let body = if chunked {
        String::from_utf8_lossy(&dechunk(raw_body)).into_owned()
    } else {
        String::from_utf8_lossy(raw_body).into_owned()
    };
    Ok(HttpReply { status, body })
}

fn port_from_startup_log(text: &str) -> Option<u16> {
    let marker = "serve: http://127.0.0.1:";
    let after = text.find(marker)? + marker.len();
    let digits: String = text[after..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<u16>().ok()
}

struct ServeProcess {
    child: Child,
    log_path: PathBuf,
}

impl ServeProcess {
    fn spawn_configured(
        db_env: (&str, &str),
        cwd: &Path,
        ws_root: &Path,
        cas_dir: Option<&Path>,
        anchors: &Path,
        scratch: &Path,
        tag: &str,
    ) -> Self {
        let home = scratch.join(format!("serve-home-{tag}"));
        let xdg = scratch.join(format!("serve-xdg-{tag}"));
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&xdg).expect("xdg");
        let log_path = scratch.join(format!("serve-{tag}.log"));
        let log = fs::File::create(&log_path).expect("serve log");
        let stdout = log.try_clone().expect("clone log");
        let path_env = std::env::var("PATH").unwrap_or_default();

        let mut cmd = Command::new(SPAWN_BIN);
        cmd.arg("serve")
            .current_dir(cwd)
            .env_clear()
            .env("PATH", path_env)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_SERVE_ADDRESS", "127.0.0.1:0")
            .env(db_env.0, db_env.1)
            .env("SPAWN_WORKSPACE_ROOT", ws_root)
            .env("SPAWN_TRUST_ANCHORS_FILE", anchors)
            // `init_bare_source_repo(scratch)`: the live anchor is scoped to it.
            .env("SPAWN_MISSION_REPO", scratch.join("source.git"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(log));
        if let Some(cas) = cas_dir {
            cmd.env("SPAWN_D6_CAS_DIR", cas);
        }
        if let Some(pgpass) = std::env::var_os("PGPASSFILE") {
            cmd.env("PGPASSFILE", pgpass);
        }
        let child = cmd.spawn().expect("spawn serve");
        Self { child, log_path }
    }

    fn start(db_url: &str, ws_root: &Path, cas_dir: &Path, anchors: &Path, scratch: &Path) -> Self {
        Self::spawn_configured(
            ("SPAWN_SERVE_DATABASE_URL", db_url),
            scratch,
            ws_root,
            Some(cas_dir),
            anchors,
            scratch,
            "full",
        )
    }

    fn start_thin(db_url: &str, thin_ws_root: &Path, anchors: &Path, scratch: &Path) -> Self {
        Self::spawn_configured(
            ("SPAWN_DATABASE_URL", db_url),
            thin_ws_root,
            thin_ws_root,
            None,
            anchors,
            scratch,
            "thin",
        )
    }

    fn bound_port(&mut self) -> Result<u16, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!(
                    "spawn serve exited early ({status}); log:\n{}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                ));
            }
            if let Ok(text) = fs::read_to_string(&self.log_path)
                && let Some(port) = port_from_startup_log(&text)
            {
                return Ok(port);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for serve port; log:\n{}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn get(&mut self, path_and_query: &str) -> Result<HttpReply, String> {
        let port = self.bound_port()?;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut last_err = String::new();
        for _ in 0..40 {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                Ok(mut stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(30)))
                        .map_err(|e| e.to_string())?;
                    let req = format!(
                        "GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
                    );
                    stream
                        .write_all(req.as_bytes())
                        .map_err(|e| e.to_string())?;
                    let mut raw = Vec::new();
                    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
                    return parse_http_reply(&raw);
                }
                Err(err) => {
                    last_err = err.to_string();
                    std::thread::sleep(Duration::from_millis(75));
                }
            }
        }
        Err(format!("GET {path_and_query} failed: {last_err}"))
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn scenario_1_happy_path_end_to_end_and_api_features_single_truth() {
    let env = TruthE2eEnv::new("s1_happy");
    let (task_id, _, cand_sha) = env.execute_candidate_and_gate(
        "w-happy",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# w2 verified\n",
        GateSigningMode::Valid,
        false,
    );

    let exported = env.export_chain(task_id);
    assert!(
        exported.status.success(),
        "export-chain stderr={}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let verified = env.verify_chain_stdin(&exported.stdout);
    assert_eq!(
        verified.status.code(),
        Some(0),
        "verify-chain stdout={} stderr={}",
        String::from_utf8_lossy(&verified.stdout),
        String::from_utf8_lossy(&verified.stderr)
    );
    let verify_json: Value = serde_json::from_slice(&verified.stdout).expect("verify JSON");
    assert_eq!(verify_json["ok"], true);

    let land_out = env.task_land(task_id);
    assert_eq!(
        land_out.status.code(),
        Some(0),
        "task land stdout={} stderr={}",
        String::from_utf8_lossy(&land_out.stdout),
        String::from_utf8_lossy(&land_out.stderr)
    );
    assert_eq!(source_main_oid(&env.source_git), cand_sha);

    let api = env.fetch_api_features();
    let row = feature_row(&api, "cap-workspace-toolchain");
    assert_eq!(row["single_truth"]["kind"], "verified", "{row}");
    assert_eq!(row["single_truth"]["commit"], cand_sha);
    assert!(
        row["single_truth"]["proof_hash"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:")),
        "{row}"
    );
    assert!(
        api["missions"][0]["graph"]["single_truth_counts"]["verified"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "{}",
        api["missions"][0]["graph"]
    );
}

#[test]
fn scenario_2_undefined_feature_assign_refused_without_persisted_rows() {
    let env = TruthE2eEnv::new("s2_undef");
    let synth_reg = env.base_dir.join("synthetic-undefined-registry.json");
    fs::write(
        &synth_reg,
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "initiative_id": "demo",
            "boundary": {
                "project_name": "Demo",
                "description": "Synthetic undefined registry",
                "included_categories": [],
                "exclusions": []
            },
            "features": [
                {
                    "id": "cap-synthetic-undefined",
                    "title": "Synthetic Undefined Capability",
                    "kind": "capability",
                    "summary": "Intentionally lacks verification spec",
                    "files": ["clippy.toml"]
                }
            ]
        }))
        .expect("serialize synthetic undefined registry"),
    )
    .expect("write synthetic undefined registry");
    let mission_str = env.mission_id.to_string();
    let cas_str = env.cas_dir.to_string_lossy().to_string();
    let synth_reg_str = synth_reg.to_string_lossy().to_string();
    let out = env.run_spawn(
        &[
            "task",
            "assign",
            "--mission",
            &mission_str,
            "--kind",
            "ephemeral",
            "--worker",
            "w-undef",
            "--feature",
            "cap-synthetic-undefined",
            "--cas-dir",
            &cas_str,
            "--again",
            "--registry",
            &synth_reg_str,
        ],
        None,
    );
    assert!(
        !out.status.success(),
        "undefined feature assignment unexpectedly succeeded"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("undefined feature"),
        "expected undefined feature error, got: {stderr}"
    );
    let board = env.store.mission_board(50).expect("mission_board");
    let tasks = board["missions"]
        .as_array()
        .expect("missions")
        .iter()
        .find(|m| m["id"] == env.mission_id)
        .expect("mission")["tasks"]
        .as_array()
        .expect("tasks");
    assert!(
        tasks.is_empty(),
        "expected 0 persisted tasks, got {tasks:?}"
    );
}

#[test]
fn scenario_3_out_of_lease_tamper_refused_before_advancing_main() {
    let env = TruthE2eEnv::new("s3_oob");
    let (task_id, base_sha, _) = env.execute_candidate_and_gate(
        "w-oob",
        "cap-workspace-toolchain",
        "crates/other/outside.rs",
        "pub fn outside() -> i32 { 999 }\n",
        GateSigningMode::Valid,
        false,
    );

    let exported = env.export_chain(task_id);
    assert!(exported.status.success());
    let verified = env.verify_chain_stdin(&exported.stdout);
    assert_eq!(verified.status.code(), Some(1));
    let verify_json: Value = serde_json::from_slice(&verified.stdout).expect("verify JSON");
    assert_eq!(verify_json["ok"], false);
    assert!(
        verify_json["violations"]
            .as_array()
            .expect("violations")
            .iter()
            .any(|v| v["type"] == "touched_outside_scope"),
        "{verify_json}"
    );

    let land_out = env.task_land(task_id);
    assert!(!land_out.status.success(), "out-of-lease landing must fail");
    let land_stderr = String::from_utf8_lossy(&land_out.stderr);
    assert!(
        land_stderr.contains("touched_outside_scope"),
        "expected touched_outside_scope, got: {land_stderr}"
    );
    assert_eq!(source_main_oid(&env.source_git), base_sha);
}

#[test]
fn scenario_4_missing_tampered_and_untrusted_signatures_refused() {
    // 4a. Missing gate attestation signature.
    {
        let env = TruthE2eEnv::new("s4_missing_sig");
        let base_sha = source_main_oid(&env.source_git);
        let (task_id, _) = env.assign_feature_ok("w-nosig", "cap-workspace-toolchain", false);
        let cand_sha = env.produce_commit(task_id, "clippy.toml", "msrv = \"1.95\"\n# no sig\n");
        let _ = env.deliver_and_seal_handoff(task_id, &cand_sha, "clippy.toml");

        let land_out = env.task_land(task_id);
        assert!(!land_out.status.success(), "unverified task must not land");
        let stderr = String::from_utf8_lossy(&land_out.stderr);
        assert!(
            stderr.contains("missing_independent_verification"),
            "expected missing_independent_verification, got: {stderr}"
        );
        assert_eq!(source_main_oid(&env.source_git), base_sha);
    }

    // 4b. Tampered dummy `"S".repeat(86)` signature: refused by `task land` AND `unproven` on HTTP API.
    {
        let env = TruthE2eEnv::new("s4_bad_sig");
        let (task_id, base_sha, _) = env.execute_candidate_and_gate(
            "w-badsig",
            "cap-workspace-toolchain",
            "clippy.toml",
            "msrv = \"1.95\"\n# forged\n",
            GateSigningMode::TamperedDummy,
            false,
        );

        let land_out = env.task_land(task_id);
        assert!(!land_out.status.success(), "dummy sig must not land");
        let stderr = String::from_utf8_lossy(&land_out.stderr);
        assert!(
            stderr.contains("invalid_attestation_signature"),
            "expected invalid_attestation_signature, got: {stderr}"
        );
        assert_eq!(source_main_oid(&env.source_git), base_sha);

        let api = env.fetch_api_features();
        let row = feature_row(&api, "cap-workspace-toolchain");
        assert_eq!(row["single_truth"]["kind"], "unproven", "{row}");
        assert!(
            row["single_truth"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("invalid_attestation_signature")),
            "{row}"
        );
    }

    // 4c. Untrusted Ed25519 key signature: refused by `task land` and `main` untouched.
    {
        let env = TruthE2eEnv::new("s4_untrusted");
        let rogue_key = SigningKey::from_seed(&[99u8; 32]).expect("rogue key");
        let (task_id, base_sha, _) = env.execute_candidate_and_gate(
            "w-rogue",
            "cap-workspace-toolchain",
            "clippy.toml",
            "msrv = \"1.95\"\n# rogue\n",
            GateSigningMode::UntrustedKey(&rogue_key),
            false,
        );

        let land_out = env.task_land(task_id);
        assert!(!land_out.status.success(), "untrusted sig must not land");
        let stderr = String::from_utf8_lossy(&land_out.stderr);
        assert!(
            stderr.contains("invalid_attestation_signature")
                || stderr.contains("untrusted_attestation_signer"),
            "expected signature rejection, got: {stderr}"
        );
        assert_eq!(source_main_oid(&env.source_git), base_sha);
    }
}

#[test]
fn scenario_5_bottom_up_dependency_rollup_across_production_edge() {
    let env = TruthE2eEnv::new("s5_rollup");

    // Step A: Verify dependent `cap-dual-arch-release-pipeline` FIRST while dependency
    // `cap-workspace-toolchain` is still unproven. Lands cleanly yet reports `unproven`.
    let (task_rel, _, cand_rel) = env.execute_candidate_and_gate(
        "w-release",
        "cap-dual-arch-release-pipeline",
        "scripts/release-spawn.sh",
        "#!/usr/bin/env bash\necho release-ok\n",
        GateSigningMode::Valid,
        false,
    );
    let land_rel = env.task_land(task_rel);
    assert_eq!(
        land_rel.status.code(),
        Some(0),
        "release pipeline land stderr={}",
        String::from_utf8_lossy(&land_rel.stderr)
    );
    assert_eq!(source_main_oid(&env.source_git), cand_rel);

    let api_mid = env.fetch_api_features();
    let rel_mid = feature_row(&api_mid, "cap-dual-arch-release-pipeline");
    assert_eq!(rel_mid["single_truth"]["kind"], "unproven", "{rel_mid}");
    assert_eq!(
        rel_mid["single_truth"]["unverified_dependencies"],
        json!(["cap-workspace-toolchain"]),
        "{rel_mid}"
    );
    let tool_mid = feature_row(&api_mid, "cap-workspace-toolchain");
    assert_eq!(tool_mid["single_truth"]["kind"], "unproven", "{tool_mid}");

    // Step B: Verify root dependency `cap-workspace-toolchain` (also exercising default
    // local repo `docs/feature-map/registry.json` discovery without `--registry`).
    let (task_tool, _, cand_tool) = env.execute_candidate_and_gate(
        "w-tool",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# verified\n",
        GateSigningMode::Valid,
        true,
    );
    let land_tool = env.task_land(task_tool);
    assert_eq!(
        land_tool.status.code(),
        Some(0),
        "toolchain land stderr={}",
        String::from_utf8_lossy(&land_tool.stderr)
    );
    assert_eq!(source_main_oid(&env.source_git), cand_tool);

    let api_done = env.fetch_api_features();
    let tool_done = feature_row(&api_done, "cap-workspace-toolchain");
    let rel_done = feature_row(&api_done, "cap-dual-arch-release-pipeline");
    assert_eq!(tool_done["single_truth"]["kind"], "verified", "{tool_done}");
    assert_eq!(tool_done["single_truth"]["commit"], cand_tool);
    assert_eq!(rel_done["single_truth"]["kind"], "verified", "{rel_done}");
    assert_eq!(rel_done["single_truth"]["commit"], cand_rel);
}

#[test]
fn scenario_3b_unverified_live_drift_when_anchor_ships_unverified_landing() {
    let env = TruthE2eEnv::new("s3b_drift");
    let (task_id, base_sha, cand_sha) = env.execute_candidate_and_gate(
        "w-drift",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# unverified drift\n",
        GateSigningMode::TamperedDummy,
        false,
    );

    env.store
        .integrator_record(&json!({
            "type": "task.landed",
            "id": task_id,
            "from": base_sha,
            "to": cand_sha,
        }))
        .expect("record task.landed");
    let source_str = env.source_git.to_string_lossy().to_string();
    let owner_ref = format!("refs/spawn-owner/{cand_sha}");
    let push_req = env
        .store
        .source_push_request(
            &source_str,
            &cand_sha,
            &owner_ref,
            &spawn_postgres::PushRequest::default(),
        )
        .expect("source.push_requested");
    env.store
        .integrator_record(&json!({
            "type": "source.moved",
            "source": source_str,
            "from": base_sha,
            "to": cand_sha,
            "request": push_req,
            "by": "human",
        }))
        .expect("source.moved");
    let deploy_event = env
        .store
        .deploy_record(&json!({
            "type": "deploy.finished",
            "ok": true,
            "head": cand_sha,
            "by": "landing",
            "reason": "",
        }))
        .expect("deploy.finished");

    let api = env.fetch_api_features();
    let drift = feature_row(&api, "cap-workspace-toolchain");
    assert_eq!(
        drift["single_truth"]["kind"], "unverified_live_drift",
        "{drift}"
    );
    assert_eq!(
        drift["single_truth"]["deploy_event"], deploy_event,
        "{drift}"
    );
    assert!(
        drift["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains(&format!("task #{task_id}"))),
        "{drift}"
    );
    assert_eq!(
        feature_row(&api, "cap-dual-arch-release-pipeline")["single_truth"]["kind"],
        "unproven"
    );
    assert_eq!(
        feature_row(&api, "cap-cli-entrypoint")["single_truth"]["kind"],
        "unproven"
    );
    assert_eq!(
        api["missions"][0]["graph"]["single_truth_counts"]["unverified_live_drift"],
        1
    );
}

fn query_task_state_and_held(client: &mut postgres::Client, task_id: i64) -> (String, Option<i64>) {
    client
        .query_one(
            "select state, held_by from mission_tasks where id = $1",
            &[&task_id],
        )
        .map(|row| (row.get(0), row.get(1)))
        .expect("query task state and held_by")
}

fn hold_landing_task(env: &TruthE2eEnv, task_id: i64, base_sha: &str) -> i64 {
    let source_str = env.source_git.to_string_lossy().to_string();
    let lock = env.store.source_hold_lock(&source_str).expect("hold lock");
    let held = env
        .store
        .source_hold(&source_str, base_sha, 60, Some("hold for abort test"))
        .expect("source_hold");
    drop(lock);
    let hold_id = held["hold"].as_i64().expect("hold id");
    assert!(
        env.store
            .task_held(task_id, hold_id, &source_str)
            .expect("task_held")
            .is_some(),
        "landing task must bind hold_id"
    );
    hold_id
}

#[test]
fn scenario_6_abort_landing_cli_clears_landing_state_leases_and_respects_l1() {
    let env = TruthE2eEnv::new("s6_abort_landing");
    let (task_id, base_sha, _) = env.execute_candidate_and_gate(
        "w-abort-landing",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# abort landing test\n",
        GateSigningMode::Valid,
        false,
    );
    let hold_id = hold_landing_task(&env, task_id, &base_sha);

    let mut client =
        postgres::Client::connect(&env.db_url, postgres::NoTls).expect("connect admin client");
    assert_eq!(
        query_task_state_and_held(&mut client, task_id),
        ("landing".to_string(), Some(hold_id))
    );

    let id_str = task_id.to_string();
    let run_abort = || {
        env.run_spawn(
            &[
                "task",
                "abort-landing",
                "--id",
                &id_str,
                "--reason",
                "operator abort",
            ],
            None,
        )
    };

    // While another connection holds L1 (`1399957337`), CLI abort-landing must refuse cleanly.
    client
        .batch_execute("select pg_advisory_lock(1399957337)")
        .expect("acquire L1");
    let blocked = run_abort();
    assert!(
        !blocked.status.success(),
        "abort-landing must fail while L1 is held"
    );
    let blocked_stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        blocked_stderr.contains("55P03") || blocked_stderr.contains("landing push is in flight"),
        "expected L1 busy refusal, got: {blocked_stderr}"
    );
    assert_eq!(
        query_task_state_and_held(&mut client, task_id),
        ("landing".to_string(), Some(hold_id))
    );

    let unlocked: bool = client
        .query_one("select pg_advisory_unlock(1399957337)", &[])
        .expect("release L1")
        .get(0);
    assert!(unlocked);

    // After L1 is released, CLI abort-landing succeeds, cancels task, clears held_by,
    // releases leases, and leaves mission gate_aborts untouched.
    let ok = run_abort();
    assert!(
        ok.status.success(),
        "abort-landing failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let reply: Value = serde_json::from_slice(&ok.stdout).expect("abort-landing JSON");
    assert_eq!(reply["task"], task_id);
    assert_eq!(reply["aborted_landing"], true);
    assert_eq!(reply["reason"], "operator abort");
    assert_eq!(
        query_task_state_and_held(&mut client, task_id),
        ("cancelled".to_string(), None)
    );

    let remaining_leases: i64 = client
        .query_one(
            "select count(*) from coord_leases where task = $1",
            &[&task_id],
        )
        .expect("count leases")
        .get(0);
    assert_eq!(remaining_leases, 0, "leases must be released on abort");

    let gate_aborts: i32 = client
        .query_one(
            "select gate_aborts from mission_missions where id = $1",
            &[&env.mission_id],
        )
        .expect("gate_aborts")
        .get(0);
    assert_eq!(
        gate_aborts, 0,
        "operator abort-landing must not increment gate_aborts"
    );

    // Reassigning the same feature now succeeds because clippy.toml's lease was freed.
    let (next_task, _) = env.assign_feature_ok("w-after-abort", "cap-workspace-toolchain", false);
    assert_ne!(next_task, task_id);
}

fn assert_thin_proven_row(
    api: &Value,
    expected_kind: &str,
    cand_sha: &str,
    deploy_event: Option<i64>,
) {
    assert!(api["missions"][0]["verification_error"].is_null(), "{api}");
    let row = feature_row(api, "cap-workspace-toolchain");
    assert_eq!(row["single_truth"]["kind"], expected_kind, "{row}");
    assert_eq!(row["single_truth"]["commit"], cand_sha, "{row}");
    assert!(
        row["single_truth"]["proof_hash"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:")),
        "{row}"
    );
    if let Some(ev) = deploy_event {
        assert_eq!(row["single_truth"]["deploy_event"], ev, "{row}");
    }
}

fn assert_thin_tamper_rejected(api: &Value, expected_kind: &str, deploy_event: Option<i64>) {
    let row = feature_row(api, "cap-workspace-toolchain");
    assert_eq!(row["single_truth"]["kind"], expected_kind, "{row}");
    if let Some(ev) = deploy_event {
        assert_eq!(row["single_truth"]["deploy_event"], ev, "{row}");
    }
    assert!(
        row["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("verify_chain refused")),
        "{row}"
    );
}

#[test]
fn scenario_7_thin_control_plane_self_authenticating_verification() {
    let env = TruthE2eEnv::new("s7_thin_cp");
    let (task_id, _, cand_sha) = env.execute_candidate_and_gate(
        "w-thin-cp",
        "cap-workspace-toolchain",
        "clippy.toml",
        "msrv = \"1.95\"\n# w4a thin control-plane\n",
        GateSigningMode::Valid,
        false,
    );

    let land_out = env.task_land(task_id);
    assert_eq!(
        land_out.status.code(),
        Some(0),
        "task land stdout={} stderr={}",
        String::from_utf8_lossy(&land_out.stdout),
        String::from_utf8_lossy(&land_out.stderr)
    );
    assert_eq!(source_main_oid(&env.source_git), cand_sha);

    let (saved_digest, saved_bundle) = env
        .store
        .get_chain_bundle(task_id)
        .expect("query coord_chain_bundles")
        .expect("landed contracted task must persist ChainBundle");

    // Host B: empty SPAWN_WORKSPACE_ROOT (no `.d6/cas`), only SPAWN_DATABASE_URL + SPAWN_TRUST_ANCHORS_FILE.
    let thin_ws_root = env.base_dir.join("thin-host-empty-ws");
    fs::create_dir_all(&thin_ws_root).expect("create empty thin ws");
    assert!(!thin_ws_root.join(".d6").exists());

    let api_verified = env.fetch_api_features_thin(&thin_ws_root);
    assert_thin_proven_row(&api_verified, "verified", &cand_sha, None);
    let other_row = feature_row(&api_verified, "cap-dual-arch-release-pipeline");
    assert_eq!(other_row["single_truth"]["kind"], "unproven", "{other_row}");
    assert_eq!(
        other_row["single_truth"]["reason"], "no cryptographically verified task for feature",
        "{other_row}"
    );

    // Tampering persisted `bundle` fails closed on Host B (`unproven`).
    let mut tampered_bundle = saved_bundle.clone();
    tampered_bundle["links"][0]["attestation"]["signature"] = json!("A".repeat(86));
    env.store
        .save_chain_bundle(task_id, &saved_digest, &tampered_bundle)
        .expect("persist tampered bundle");
    assert_thin_tamper_rejected(
        &env.fetch_api_features_thin(&thin_ws_root),
        "unproven",
        None,
    );

    // Restoring valid bundle + `deploy.finished` promotes to `live`.
    env.store
        .save_chain_bundle(task_id, &saved_digest, &saved_bundle)
        .expect("restore valid bundle");
    let deploy_event = env
        .store
        .deploy_record(&json!({
            "type": "deploy.finished",
            "ok": true,
            "head": cand_sha,
            "by": "landing",
            "reason": "",
        }))
        .expect("deploy.finished");
    assert_thin_proven_row(
        &env.fetch_api_features_thin(&thin_ws_root),
        "live",
        &cand_sha,
        Some(deploy_event),
    );

    // Tampering persisted bundle after deploy fails closed (`unverified_live_drift`).
    env.store
        .save_chain_bundle(task_id, &saved_digest, &tampered_bundle)
        .expect("re-tamper bundle");
    assert_thin_tamper_rejected(
        &env.fetch_api_features_thin(&thin_ws_root),
        "unverified_live_drift",
        Some(deploy_event),
    );
}

fn push_external_main_commit(
    source_git: &Path,
    clone_dir: &Path,
    rel_file: &str,
    content: &str,
    message: &str,
) -> String {
    let source_str = source_git.to_string_lossy().to_string();
    let clone_str = clone_dir.to_string_lossy().to_string();
    git_cmd(&["clone", "-q", &source_str, &clone_str]);
    let target = clone_dir.join(rel_file);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(&target, content).expect("write external main edit");
    let sha = commit_all(clone_dir, message);
    git_cmd(&[
        "-C",
        &clone_str,
        "push",
        "-q",
        "origin",
        "HEAD:refs/heads/main",
    ]);
    sha
}

fn run_spawn_minimal_env(cwd: &Path, db_url: &str, args: &[&str]) -> Output {
    let path_env = std::env::var("PATH").unwrap_or_default();
    Command::new(SPAWN_BIN)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", path_env)
        .env("SPAWN_DATABASE_URL", db_url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run spawn minimal env")
}

fn assign_feature_minimal_env(
    env: &TruthE2eEnv,
    cas_dir: &Path,
    worker: &str,
    feature: &str,
    brief: &str,
) -> Output {
    let mission_str = env.mission_id.to_string();
    let reg_str = registry_path().to_string_lossy().to_string();
    let cas_str = cas_dir.to_string_lossy().to_string();
    run_spawn_minimal_env(
        &env.base_dir,
        &env.db_url,
        &[
            "task",
            "assign",
            "--mission",
            &mission_str,
            "--kind",
            "ephemeral",
            "--worker",
            worker,
            "--feature",
            feature,
            "--registry",
            &reg_str,
            "--cas-dir",
            &cas_str,
            "--brief",
            brief,
        ],
    )
}

fn verify_hydrated_task_chain(env: &TruthE2eEnv, task_id: i64, base_oid: &str, snap_id: &str) {
    let cand_sha = env.produce_commit(task_id, "clippy.toml", "msrv = \"1.95\"\n# hydrated base\n");
    let handoff_digest = env.deliver_and_seal_handoff(task_id, &cand_sha, "clippy.toml");
    env.record_gate_verdict(
        task_id,
        base_oid,
        &cand_sha,
        handoff_digest,
        GateSigningMode::Valid,
    );
    let export_out = env.export_chain(task_id);
    assert!(
        export_out.status.success(),
        "export-chain failed: {}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let bundle: ChainBundle = serde_json::from_slice(&export_out.stdout).expect("parse bundle");
    assert_eq!(bundle.anchor.commit.as_str(), base_oid);
    assert_eq!(bundle.anchor.snapshot.to_string(), snap_id);
    let changed_paths: BTreeSet<&str> = bundle.links[0]
        .merkle_changes
        .iter()
        .map(|entry| entry.path().as_str())
        .collect();
    assert_eq!(changed_paths, BTreeSet::from(["clippy.toml"]));
    let verify_out = env.verify_chain_stdin(&export_out.stdout);
    assert!(
        verify_out.status.success(),
        "verify-chain failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
}

fn assert_unmarked_cas_fails_closed(env: &TruthE2eEnv) {
    let commit_3 = push_external_main_commit(
        &env.source_git,
        &env.base_dir.join("ext-ff-c3"),
        "README-external.md",
        "external rollout v3\n",
        "external fast-forward rollout v3",
    );
    let unmarked_cas = env.base_dir.join("unmarked-cas");
    fs::create_dir_all(&unmarked_cas).expect("unmarked cas dir");
    let fail_out = assign_feature_minimal_env(
        env,
        &unmarked_cas,
        "w-fail-closed",
        "cap-project-documentation",
        "must fail closed",
    );
    assert!(
        !fail_out.status.success(),
        "unmarked --cas-dir must fail closed"
    );
    assert!(
        env.store
            .get_snapshot_by_oid(&commit_3)
            .expect("q c3")
            .is_none(),
        "commit_3 must remain un-imported"
    );
}

#[test]
fn external_fast_forward_main_auto_hydrates_on_assign_and_verifies_chain() {
    let env = TruthE2eEnv::new("e2e_ext_main_hydrate");
    let commit_1 = source_main_oid(&env.source_git);
    let snap_1 = env
        .store
        .get_snapshot_by_oid(&commit_1)
        .expect("q c1")
        .expect("c1 snapshot");

    let commit_2 = push_external_main_commit(
        &env.source_git,
        &env.base_dir.join("ext-ff-c2"),
        "README-external.md",
        "external rollout v2\n",
        "external fast-forward rollout",
    );
    assert_eq!(source_main_oid(&env.source_git), commit_2);
    assert!(
        env.store
            .get_snapshot_by_oid(&commit_2)
            .expect("q c2")
            .is_none(),
        "commit_2 must start un-imported before task assign"
    );

    // Exact live `orb` CLI shape: only PATH + SPAWN_DATABASE_URL + `--cas-dir <ws>/.d6/cas`.
    let assign_out = assign_feature_minimal_env(
        &env,
        &env.cas_dir,
        "w-ext-main",
        "cap-workspace-toolchain",
        "hydrate external main",
    );
    assert!(
        assign_out.status.success(),
        "assign --feature with --cas-dir failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&assign_out.stdout),
        String::from_utf8_lossy(&assign_out.stderr)
    );
    let body_1: Value = serde_json::from_slice(&assign_out.stdout).expect("assign 1 json");
    let t1 = body_1["task"].as_i64().expect("task 1 id");
    assert_eq!(body_1["contract"]["base"], commit_2);

    let snap_2 = env
        .store
        .get_snapshot_by_oid(&commit_2)
        .expect("q c2 after assign")
        .expect("commit_2 hydrated into spawn_snapshots");
    assert_eq!(snap_2.parents, vec![snap_1.id]);

    // Second assignment against already-hydrated commit_2 hits the fast path idempotently.
    let assign_2_out = assign_feature_minimal_env(
        &env,
        &env.cas_dir,
        "w-ext-main-2",
        "cap-dual-arch-release-pipeline",
        "idempotent fast path",
    );
    assert!(
        assign_2_out.status.success(),
        "second assign failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&assign_2_out.stdout),
        String::from_utf8_lossy(&assign_2_out.stderr)
    );
    let t2 = serde_json::from_slice::<Value>(&assign_2_out.stdout).expect("assign 2 json")["task"]
        .as_i64()
        .expect("task 2 id");
    let held_1 = env.store.task_contract_held(t1).expect("q h1").expect("h1");
    let held_2 = env.store.task_contract_held(t2).expect("q h2").expect("h2");
    assert_eq!(held_2.contract.base, held_1.contract.base);

    verify_hydrated_task_chain(&env, t1, &commit_2, &snap_2.id);
    assert_unmarked_cas_fails_closed(&env);
}

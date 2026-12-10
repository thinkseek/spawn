//! Adversarial Wave 4D-3 E2E suite: continuous multi-link Feature Map
//! verification across fission (`spawn task split`), parallel disjoint work,
//! out-of-ID-order reconvergence, horizontal continuity breaks, live warm-cache
//! invalidation on thin control planes, Axiom-2 CLI negative enforcement, and
//! autonomous contracted objective fan-out (`spawn integrate --once`).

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
    AttestationKind, AttestationStatement, BaseRef, Canonical, ChainBundle, HandoffPacket,
    MergeCandidateBinding, NonEmpty, Outcome, RepoPath, ResultMerge, Sha256, Text,
    attestation_statement_bytes, merkle_changes_digest,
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
            "spawn-w4d3-e2e-{tag}-{}-{nanos:x}",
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
        .env("GIT_AUTHOR_NAME", "w4d3-e2e")
        .env("GIT_AUTHOR_EMAIL", "w4d3-e2e@example.invalid")
        .env("GIT_COMMITTER_NAME", "w4d3-e2e")
        .env("GIT_COMMITTER_EMAIL", "w4d3-e2e@example.invalid")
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
            .map(|r| Self::parse_row(r).map(|s| (s.id.clone(), s)))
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
            .map(|r| Self::parse_row(r).map(|s| (s.id.clone(), s)))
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
        let seq = self
            .0
            .cas_ref(
                project,
                name,
                Self::to_pg_kind(kind),
                exp.as_deref(),
                &new_snapshot.to_string(),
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
        let seq = self
            .0
            .land_main_ref(
                project,
                name,
                exp.as_deref(),
                &new_snapshot.to_string(),
                task_id,
                reason,
            )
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
    commit_all(&seed, "w4d3 e2e base");

    let source_git = base_dir.join("source.git");
    let source_str = source_git.to_string_lossy().to_string();
    git_cmd(&["clone", "-q", "--bare", &seed_str, &source_str]);
    source_git
}

fn write_trust_anchors(base_dir: &Path) -> (PathBuf, SigningKey, &'static str, Sha256) {
    let gate_key = SigningKey::from_seed(&[83u8; 32]).expect("gate key");
    let verifier = "gate-w4d3-e2e";
    let verifier_digest = Sha256::of(b"w4d3-gate-runner-v1");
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

struct ForkE2eEnv {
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

impl ForkE2eEnv {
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
        let thin_ws_root = base_dir.join("thin-ws");
        fs::create_dir_all(&thin_ws_root).expect("thin ws");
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
                "w4d3-e2e-snapshots",
                &source_git,
                "w4d3-base",
            )
            .expect("import base to D6");

        let backlog = base_dir.join("backlog");
        fs::create_dir_all(&backlog).expect("backlog");
        let reg = registry_path();
        let mission_id = store
            .mission_add(
                "Wave 4D-3 Continuous Chain E2E",
                &json!([source_str]),
                "human",
            )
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

    fn run_spawn_env(
        &self,
        cwd: &Path,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
        extra_env: &[(&str, &str)],
    ) -> Output {
        let path_env = std::env::var("PATH").unwrap_or_default();
        let home = self.base_dir.join("cli-home");
        let xdg = self.base_dir.join("cli-xdg");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&xdg).expect("xdg");
        let mut cmd = Command::new(SPAWN_BIN);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", path_env)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_DATABASE_URL", &self.db_url)
            .env("SPAWN_WORKSPACE_ROOT", &self.ws_root)
            .env("SPAWN_D6_CAS_DIR", &self.cas_dir)
            .env("SPAWN_TRUST_ANCHORS_FILE", &self.anchors_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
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
        self.run_spawn_env(&self.base_dir, args, stdin_bytes, &[])
    }

    fn assign_contracted_parent(&self, worker: &str, leases: &Value) -> i64 {
        let contract_path = self.base_dir.join(format!("parent-{worker}.json"));
        let body = json!({
            "goal": "Parent split contract",
            "leases": leases,
            "invariants": [{"type": "leases_respected"}, {"type": "no_build_time_code"}],
            "acceptance": [{"type": "check", "name": "clippy"}]
        });
        fs::write(
            &contract_path,
            serde_json::to_vec_pretty(&body).expect("json"),
        )
        .expect("write");
        let (ms, cp, cas) = (
            self.mission_id.to_string(),
            contract_path.to_string_lossy().to_string(),
            self.cas_dir.to_string_lossy().to_string(),
        );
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
                &cp,
                "--cas-dir",
                &cas,
                "--again",
            ],
            None,
        );
        assert!(
            out.status.success(),
            "assign parent failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).expect("assign JSON")["task"]
            .as_i64()
            .expect("task id")
    }

    fn run_task_split(&self, parent_id: i64, split_spec: &Value, tag: &str) -> Output {
        let split_path = self.base_dir.join(format!("split-{tag}.json"));
        fs::write(
            &split_path,
            serde_json::to_vec_pretty(split_spec).expect("json"),
        )
        .expect("write");
        let (id, sp, cas) = (
            parent_id.to_string(),
            split_path.to_string_lossy().to_string(),
            self.cas_dir.to_string_lossy().to_string(),
        );
        self.run_spawn(
            &["task", "split", &id, "--split-file", &sp, "--cas-dir", &cas],
            None,
        )
    }

    fn setup_forked_pair(&self, tag: &str) -> (i64, i64, i64, String) {
        let leases = json!([
            {"path": {"file": "clippy.toml"}, "mode": "exclusive"},
            {"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}
        ]);
        let parent_id = self.assign_contracted_parent(&format!("w-parent-{tag}"), &leases);
        let inv = json!([{"type": "leases_respected"}, {"type": "no_build_time_code"}]);
        let acc = json!([{"type": "check", "name": "clippy"}]);
        let split_spec = json!({
            "parent_budget": 100,
            "children": [
                {
                    "worker": format!("w-c1-{tag}"),
                    "goal": "Deliver cap-dual-arch-release-pipeline",
                    "leases": [{"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 40
                },
                {
                    "worker": format!("w-c2-{tag}"),
                    "goal": "Deliver cap-workspace-toolchain",
                    "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 60
                }
            ]
        });
        let out = self.run_task_split(parent_id, &split_spec, tag);
        assert!(
            out.status.success(),
            "task split failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).expect("split JSON");
        assert_eq!(body["parent_task"], parent_id);
        let c1 = body["children"][0]["task"].as_i64().expect("child1 id");
        let c2 = body["children"][1]["task"].as_i64().expect("child2 id");
        assert!(c1 < c2, "expected child1 ({c1}) < child2 ({c2})");
        (
            parent_id,
            c1,
            c2,
            body["parent_contract"]
                .as_str()
                .expect("parent_contract")
                .to_string(),
        )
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

    fn import_source_to_d6(&self, reason: &str) {
        GitBorderAdapter::new()
            .import_bare_repo(
                &self.cas_merkle,
                &self.ledger,
                "w4d3-e2e-snapshots",
                &self.source_git,
                reason,
            )
            .expect("import bare repo to D6");
    }

    fn produce_commit_from(
        &self,
        task_id: i64,
        base_rev: &str,
        rel_file: &str,
        content: &str,
        tag: &str,
    ) -> String {
        let agent_id = self.task_agent_id(task_id);
        let clone_dir = self.base_dir.join(format!("work-t{task_id}-{tag}"));
        let source_str = self.source_git.to_string_lossy().to_string();
        let clone_str = clone_dir.to_string_lossy().to_string();
        git_cmd(&["clone", "-q", &source_str, &clone_str]);
        git_cmd(&["-C", &clone_str, "checkout", "-q", base_rev]);
        let target = clone_dir.join(rel_file);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&target, content).expect("write edit");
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
        self.import_source_to_d6(&format!("cand-{task_id}-{tag}"));
        sha
    }

    fn deliver_and_seal_handoff(&self, task_id: i64, cand_sha: &str, rel_file: &str) -> Sha256 {
        self.store.task_delivered(task_id, 1).expect("delivered");
        let held = self
            .store
            .task_contract_held(task_id)
            .expect("held")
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

    fn reconverge_merge(
        &self,
        task_id: i64,
        target_base: &str,
        handoff_sha: &str,
        tag: &str,
    ) -> String {
        let clone_dir = self.base_dir.join(format!("merge-t{task_id}-{tag}"));
        let source_str = self.source_git.to_string_lossy().to_string();
        let clone_str = clone_dir.to_string_lossy().to_string();
        git_cmd(&["clone", "-q", &source_str, &clone_str]);
        git_cmd(&["-C", &clone_str, "checkout", "-q", target_base]);
        git_cmd(&[
            "-C",
            &clone_str,
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-q",
            "-m",
            &format!("reconverge task {task_id} onto {target_base}"),
            handoff_sha,
        ]);
        let merged_sha = git_cmd(&["-C", &clone_str, "rev-parse", "HEAD"]);
        git_cmd(&[
            "-C",
            &clone_str,
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/spawn/merged-{task_id}-{tag}"),
        ]);
        self.import_source_to_d6(&format!("merge-{task_id}-{tag}"));
        merged_sha
    }

    fn snapshot_sha(&self, commit_sha: &str) -> Sha256 {
        self.store
            .get_snapshot_by_oid(commit_sha)
            .expect("snapshot query")
            .unwrap_or_else(|| panic!("missing D6 snapshot for {commit_sha}"))
            .id
            .parse::<Sha256>()
            .expect("snapshot sha256")
    }

    fn export_chain(&self, task_ids: &[i64]) -> Output {
        let joined = task_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let cas_str = self.cas_dir.to_string_lossy().to_string();
        self.run_spawn(
            &[
                "context",
                "export-chain",
                "--tasks",
                &joined,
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

    fn gate_and_record_signed(
        &self,
        task_id: i64,
        judged_base_sha: &str,
        handoff_sha: &str,
        result_sha: &str,
        handoff_digest: Sha256,
        is_merged: bool,
    ) {
        let agent = self.task_agent_id(task_id);
        let held = self
            .store
            .task_contract_held(task_id)
            .expect("held query")
            .expect("held contract");
        let export_out = self.export_chain(&[task_id]);
        assert!(
            export_out.status.success(),
            "pre-gate export-chain failed: {}",
            String::from_utf8_lossy(&export_out.stderr)
        );
        let pre_bundle: ChainBundle =
            serde_json::from_slice(&export_out.stdout).expect("parse pre bundle");
        let merkle_changes = &pre_bundle.links.as_slice()[0].merkle_changes;
        let result_snap = self.snapshot_sha(result_sha);
        let result_merge = if is_merged {
            let judged_snap = self.snapshot_sha(judged_base_sha);
            let handoff_snap = self.snapshot_sha(handoff_sha);
            ResultMerge::Merged(MergeCandidateBinding {
                base_snapshot: held.contract.base.snapshot,
                judged_base: BaseRef {
                    commit: CommitId::new(judged_base_sha).expect("judged_base"),
                    snapshot: judged_snap,
                },
                handoff_commit: CommitId::new(handoff_sha).expect("handoff_commit"),
                handoff_snapshot: handoff_snap,
                result_parents: NonEmpty::new(vec![judged_snap, handoff_snap]).expect("parents"),
            })
        } else {
            ResultMerge::Direct {}
        };

        let mut gated = json!({
            "type": "task.gated",
            "id": task_id,
            "verdict": "accepted",
            "revision": 0,
            "base": judged_base_sha,
            "candidate": result_sha,
            "handoff_commit": handoff_sha,
            "handoff_digest": handoff_digest.to_string(),
            "verifier": self.verifier,
            "verifier_digest": self.verifier_digest.to_string(),
            "log": "all checks ok",
        });
        let ev_digest =
            evidence_record_digest("task.gated", &gated).expect("evidence record digest");
        let stmt = AttestationStatement {
            contract: held.digest,
            handoff: handoff_digest,
            producer: Text::new(&agent).expect("producer"),
            result: BaseRef {
                commit: CommitId::new(result_sha).expect("result_commit"),
                snapshot: result_snap,
            },
            result_merge,
            acceptance: held.contract.acceptance,
            merkle_changes_digest: merkle_changes_digest(merkle_changes),
            signer: Text::new(self.verifier).expect("signer"),
            kind: AttestationKind::Gate {
                verifier_digest: self.verifier_digest,
                evidence_digest: ev_digest,
            },
        };
        let sig = self
            .gate_key
            .sign_b64u(&attestation_statement_bytes(&stmt).expect("stmt bytes"));
        gated["attestation_signature"] = json!(sig);
        self.store
            .integrator_record(&gated)
            .expect("record task.gated");
    }

    fn land_direct_cli_and_record(&self, task_id: i64, from_sha: &str, to_sha: &str) {
        let id_str = task_id.to_string();
        let ws_str = self.ws_root.to_string_lossy().to_string();
        let land_out = self.run_spawn(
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
        );
        assert_eq!(
            land_out.status.code(),
            Some(0),
            "task land failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&land_out.stdout),
            String::from_utf8_lossy(&land_out.stderr)
        );
        assert_eq!(source_main_oid(&self.source_git), to_sha);
        self.store
            .integrator_record(&json!({
                "type": "task.landed",
                "id": task_id,
                "from": from_sha,
                "to": to_sha,
            }))
            .expect("record task.landed");
    }

    fn advance_main_and_record_merged_landing(
        &self,
        task_id: i64,
        from_sha: &str,
        to_sha: &str,
        multi_bundle: &ChainBundle,
        link_idx: usize,
    ) {
        let source_str = self.source_git.to_string_lossy().to_string();
        git_cmd(&[
            "--git-dir",
            &source_str,
            "update-ref",
            "refs/heads/main",
            to_sha,
            from_sha,
        ]);
        assert_eq!(source_main_oid(&self.source_git), to_sha);
        let held = self
            .store
            .task_contract_held(task_id)
            .expect("held")
            .expect("held contract");
        let (parents, splits) = self
            .store
            .get_split_provenance_for_contracts(&[held.digest])
            .expect("split provenance");
        let single_bundle = ChainBundle {
            anchor: multi_bundle.links[link_idx].judged_base().clone(),
            links: NonEmpty::new(vec![multi_bundle.links[link_idx].clone()]).expect("1 link"),
            parent_contracts: parents,
            splits,
            protected_paths: Vec::new(),
            protected_lists: multi_bundle.protected_lists.clone(),
        };
        let val = serde_json::to_value(&single_bundle).expect("bundle json");
        let out = self.verify_chain_stdin(val.to_string().as_bytes());
        let verified: Value = serde_json::from_slice(&out.stdout).expect("verify json");
        let digest: Sha256 = serde_json::from_value(verified["receipt"]["chain_digest"].clone())
            .unwrap_or_else(|e| panic!("merged 1-link bundle must verify: {verified} {e}"));
        let digest_hex = digest.to_string();
        self.store
            .save_chain_bundle(task_id, &digest_hex, &val)
            .expect("save merged 1-link bundle");
        self.store
            .integrator_record(&json!({
                "type": "task.landed",
                "id": task_id,
                "from": from_sha,
                "to": to_sha,
            }))
            .expect("record task.landed");
    }

    fn land_fork_out_of_id_order(
        &self,
        child1: i64,
        child2: i64,
        s0: &str,
    ) -> (String, String, ChainBundle) {
        let h1 = self.produce_commit_from(
            child1,
            s0,
            "scripts/release-spawn.sh",
            "#!/usr/bin/env bash\necho child1-reconverged\n",
            "c1",
        );
        let hd1 = self.deliver_and_seal_handoff(child1, &h1, "scripts/release-spawn.sh");

        let s1 = self.produce_commit_from(
            child2,
            s0,
            "clippy.toml",
            "msrv = \"1.95\"\n# child2 landed first\n",
            "c2",
        );
        let hd2 = self.deliver_and_seal_handoff(child2, &s1, "clippy.toml");
        self.gate_and_record_signed(child2, s0, &s1, &s1, hd2, false);
        self.land_direct_cli_and_record(child2, s0, &s1);

        let s2 = self.reconverge_merge(child1, &s1, &h1, "c1");
        self.gate_and_record_signed(child1, &s1, &h1, &s2, hd1, true);

        let export_out = self.export_chain(&[child2, child1]);
        assert!(
            export_out.status.success(),
            "export-chain failed: {}",
            String::from_utf8_lossy(&export_out.stderr)
        );
        let bundle: ChainBundle = serde_json::from_slice(&export_out.stdout).expect("bundle json");
        assert!(!bundle.parent_contracts.is_empty());
        assert!(!bundle.splits.is_empty());
        let verify_out = self.verify_chain_stdin(&export_out.stdout);
        assert_eq!(
            verify_out.status.code(),
            Some(0),
            "verify-chain stdout={} stderr={}",
            String::from_utf8_lossy(&verify_out.stdout),
            String::from_utf8_lossy(&verify_out.stderr)
        );
        let verify_json: Value = serde_json::from_slice(&verify_out.stdout).expect("verify json");
        assert_eq!(verify_json["ok"], true, "{verify_json}");
        assert_eq!(verify_json["receipt"]["link_count"], 2, "{verify_json}");
        assert_eq!(
            verify_json["receipt"]["head"]["commit"], s2,
            "{verify_json}"
        );

        self.advance_main_and_record_merged_landing(child1, &s1, &s2, &bundle, 1);
        (s1, s2, bundle)
    }

    fn fetch_api_features_full(&self) -> Value {
        let mut srv = ServeProcess::start(
            &self.db_url,
            &self.ws_root,
            &self.cas_dir,
            &self.anchors_path,
            &self.base_dir,
        );
        self.fetch_api_features_from(&mut srv)
    }

    fn fetch_api_features_thin(&self) -> Value {
        let mut srv = ServeProcess::start_thin(
            &self.db_url,
            &self.thin_ws_root,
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

    fn deploy_finished(&self, head_sha: &str) -> i64 {
        self.store
            .deploy_record(&json!({
                "type": "deploy.finished",
                "ok": true,
                "head": head_sha,
                "by": "landing",
                "reason": "",
            }))
            .expect("deploy.finished")
    }

    fn admin_client(&self) -> postgres::Client {
        postgres::Client::connect(&self.db_url, postgres::NoTls).expect("admin pg client")
    }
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
        Self {
            child: cmd.spawn().expect("spawn serve"),
            log_path,
        }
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

fn assert_both_truth(
    api: &Value,
    expected_kind: &str,
    commits: (&str, &str),
    deploy_event: Option<i64>,
) {
    assert!(api["missions"][0]["verification_error"].is_null(), "{api}");
    for (cap, commit) in [
        ("cap-workspace-toolchain", commits.0),
        ("cap-dual-arch-release-pipeline", commits.1),
    ] {
        let row = feature_row(api, cap);
        assert_eq!(row["single_truth"]["kind"], expected_kind, "{cap}: {row}");
        assert_eq!(row["single_truth"]["commit"], commit, "{cap}: {row}");
        assert!(
            row["single_truth"]["proof_hash"]
                .as_str()
                .is_some_and(|h| h.starts_with("sha256:")),
            "{cap}: {row}"
        );
        if let Some(ev) = deploy_event {
            assert_eq!(row["single_truth"]["deploy_event"], ev, "{cap}: {row}");
        }
    }
}

#[test]
fn scenario_8_fork_parallel_disjoint_out_of_order_reconvergence_full_and_thin() {
    let env = ForkE2eEnv::new("s8_fork");
    let s0 = source_main_oid(&env.source_git);
    let (parent_id, child1, child2, parent_digest) = env.setup_forked_pair("s8");

    let mut adm = env.admin_client();
    let p_state: String = adm
        .query_one(
            "select state from mission_tasks where id = $1",
            &[&parent_id],
        )
        .expect("parent state")
        .get(0);
    assert_eq!(p_state, "cancelled");
    let p_leases: i64 = adm
        .query_one(
            "select count(*) from coord_leases where task = $1",
            &[&parent_id],
        )
        .expect("parent leases")
        .get(0);
    assert_eq!(p_leases, 0);
    let split_row = adm
        .query_one(
            "select parent_depth, parent_budget, child_budgets from coord_splits where parent_contract = $1",
            &[&parent_digest],
        )
        .expect("coord_splits row");
    assert_eq!(split_row.get::<_, i32>(0), 0);
    assert_eq!(split_row.get::<_, i64>(1), 100);
    assert_eq!(split_row.get::<_, Vec<i64>>(2), vec![40_i64, 60_i64]);

    let (s1, s2, _) = env.land_fork_out_of_id_order(child1, child2, &s0);

    for api in [env.fetch_api_features_full(), env.fetch_api_features_thin()] {
        assert_both_truth(&api, "verified", (&s1, &s2), None);
    }

    let deploy_ev = env.deploy_finished(&s2);
    for api in [env.fetch_api_features_full(), env.fetch_api_features_thin()] {
        assert_both_truth(&api, "live", (&s1, &s2), Some(deploy_ev));
    }
}

fn push_uncontracted_gap_and_land_child1(
    env: &ForkE2eEnv,
    child1: i64,
    child2: i64,
    s0: &str,
    h1: &str,
    hd1: Sha256,
    uncontracted_task: bool,
) -> (String, String) {
    let s1 = env.produce_commit_from(
        child2,
        s0,
        "clippy.toml",
        "msrv = \"1.95\"\n# gap test c2\n",
        "c2",
    );
    let hd2 = env.deliver_and_seal_handoff(child2, &s1, "clippy.toml");
    env.gate_and_record_signed(child2, s0, &s1, &s1, hd2, false);
    env.land_direct_cli_and_record(child2, s0, &s1);

    // Advance main S_1 -> S_X via either an uncontracted landed task or out-of-band push.
    let clone_dir = env.base_dir.join("gap-commit-work");
    let source_str = env.source_git.to_string_lossy().to_string();
    let clone_str = clone_dir.to_string_lossy().to_string();
    git_cmd(&["clone", "-q", &source_str, &clone_str]);
    fs::write(
        clone_dir.join("crates/other/outside.rs"),
        "pub fn outside() -> i32 { 77 }\n",
    )
    .expect("write gap file");
    let s_x = commit_all(&clone_dir, "uncontracted gap commit");
    if uncontracted_task {
        let gap_id = env
            .store
            .task_assign(
                env.mission_id,
                "ephemeral",
                "w-gap-uncontracted",
                "uncontracted gap",
                "default",
            )
            .expect("assign uncontracted");
        env.store.task_delivered(gap_id, 1).expect("deliver gap");
        assert!(env.store.task_reported(gap_id, "done").expect("report gap"));
        env.store
            .integrator_record(&json!({
                "type": "task.gated",
                "id": gap_id,
                "verdict": "accepted",
                "revision": 0,
                "base": s1,
                "candidate": s_x,
                "log": "uncontracted pass",
            }))
            .expect("gate gap");
        git_cmd(&[
            "-C",
            &clone_str,
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/main",
        ]);
        env.import_source_to_d6("gap-task");
        env.store
            .integrator_record(&json!({
                "type": "task.landed",
                "id": gap_id,
                "from": s1,
                "to": s_x,
            }))
            .expect("land gap");
    } else {
        git_cmd(&[
            "-C",
            &clone_str,
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/main",
        ]);
        env.import_source_to_d6("gap-oob");
    }

    // Reconverge Child 1 onto S_X -> S_2 and land.
    let s2 = env.reconverge_merge(child1, &s_x, h1, "c1-after-gap");
    env.gate_and_record_signed(child1, &s_x, h1, &s2, hd1, true);
    let c1_export = env.export_chain(&[child1]);
    assert!(c1_export.status.success(), "c1 single export");
    let c1_bundle: ChainBundle = serde_json::from_slice(&c1_export.stdout).expect("c1 bundle");
    env.advance_main_and_record_merged_landing(child1, &s_x, &s2, &c1_bundle, 0);
    (s1, s2)
}

fn assert_gap_fail_closed(env: &ForkE2eEnv, s1: &str, s2: &str, expected_substr: &str) {
    for api in [env.fetch_api_features_full(), env.fetch_api_features_thin()] {
        let prefix = feature_row(&api, "cap-workspace-toolchain");
        assert_eq!(prefix["single_truth"]["kind"], "verified", "{prefix}");
        assert_eq!(prefix["single_truth"]["commit"], s1, "{prefix}");
        let broken = feature_row(&api, "cap-dual-arch-release-pipeline");
        assert_eq!(broken["single_truth"]["kind"], "unproven", "{broken}");
        assert!(
            broken["single_truth"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains(expected_substr)),
            "expected {expected_substr} in {broken}"
        );
    }

    let deploy_ev = env.deploy_finished(s2);
    for api in [env.fetch_api_features_full(), env.fetch_api_features_thin()] {
        let prefix = feature_row(&api, "cap-workspace-toolchain");
        assert_eq!(prefix["single_truth"]["kind"], "verified", "{prefix}");
        let drift = feature_row(&api, "cap-dual-arch-release-pipeline");
        assert_eq!(
            drift["single_truth"]["kind"], "unverified_live_drift",
            "{drift}"
        );
        assert_eq!(drift["single_truth"]["deploy_event"], deploy_ev, "{drift}");
        assert!(
            drift["single_truth"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains(expected_substr)),
            "expected {expected_substr} in {drift}"
        );
    }
}

#[test]
fn scenario_9a_unverified_gap_commits_fail_closed_on_full_and_thin() {
    for (tag, uncontracted_task, expected_substr) in [
        (
            "s9a_task_gap",
            true,
            "broken horizontal continuity after uncontracted landed task",
        ),
        ("s9a_oob_gap", false, "broken_chain_link"),
    ] {
        let env = ForkE2eEnv::new(tag);
        let s0 = source_main_oid(&env.source_git);
        let (_, child1, child2, _) = env.setup_forked_pair(tag);
        let h1 = env.produce_commit_from(
            child1,
            &s0,
            "scripts/release-spawn.sh",
            "#!/usr/bin/env bash\necho gap-child1\n",
            "c1",
        );
        let hd1 = env.deliver_and_seal_handoff(child1, &h1, "scripts/release-spawn.sh");
        let (s1, s2) = push_uncontracted_gap_and_land_child1(
            &env,
            child1,
            child2,
            &s0,
            &h1,
            hd1,
            uncontracted_task,
        );
        assert_gap_fail_closed(&env, &s1, &s2, expected_substr);
    }
}

#[test]
fn scenario_9b_live_thin_serve_warm_cache_invalidation() {
    let env = ForkE2eEnv::new("s9b_warm_thin");
    let s0 = source_main_oid(&env.source_git);
    let (_, child1, child2, parent_digest) = env.setup_forked_pair("s9b");
    let (s1, s2, _) = env.land_fork_out_of_id_order(child1, child2, &s0);
    let deploy_ev = env.deploy_finished(&s2);

    let mut srv = ServeProcess::start_thin(
        &env.db_url,
        &env.thin_ws_root,
        &env.anchors_path,
        &env.base_dir,
    );

    // Queries 1 & 2: cold + warm cache hits on SAME running process.
    for _ in 0..2 {
        let api = env.fetch_api_features_from(&mut srv);
        assert_both_truth(&api, "live", (&s1, &s2), Some(deploy_ev));
    }

    // Query 3: delete coord_splits in PG -> SAME running thin serve fails closed.
    let mut adm = env.admin_client();
    let row = adm
        .query_one(
            "select parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge, at_ms from coord_splits where parent_contract = $1",
            &[&parent_digest],
        )
        .expect("read coord_splits");
    let (p_task, p_mission, p_depth, p_budget): (i64, i64, i32, i64) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    let children_col: Vec<String> = row.get(4);
    let child_budgets_col: Vec<i64> = row.get(5);
    let split_edge_col: Value = row.get(6);
    let at_ms: i64 = row.get(7);

    adm.execute(
        "delete from coord_splits where parent_contract = $1",
        &[&parent_digest],
    )
    .expect("delete coord_splits");
    let api_deleted = env.fetch_api_features_from(&mut srv);
    for cap in ["cap-workspace-toolchain", "cap-dual-arch-release-pipeline"] {
        let r = feature_row(&api_deleted, cap);
        assert_eq!(r["single_truth"]["kind"], "unverified_live_drift", "{r}");
    }

    // Query 4: restore coord_splits -> SAME running thin serve recovers to live.
    adm.execute(
        "insert into coord_splits (parent_contract, parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge, at_ms) values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &[&parent_digest, &p_task, &p_mission, &p_depth, &p_budget, &children_col, &child_budgets_col, &split_edge_col, &at_ms],
    )
    .expect("restore coord_splits");
    let api_restored = env.fetch_api_features_from(&mut srv);
    assert_both_truth(&api_restored, "live", (&s1, &s2), Some(deploy_ev));

    // Query 5: tamper coord_chain_bundles for child1 -> SAME running thin serve fails closed.
    let (c1_dig, mut c1_bundle) = env
        .store
        .get_chain_bundle(child1)
        .expect("get c1 bundle")
        .expect("c1 bundle");
    c1_bundle["links"][0]["attestation"]["signature"] = json!("B".repeat(86));
    env.store
        .save_chain_bundle(child1, &c1_dig, &c1_bundle)
        .expect("tamper c1 bundle");
    let api_tampered = env.fetch_api_features_from(&mut srv);
    assert_eq!(
        feature_row(&api_tampered, "cap-workspace-toolchain")["single_truth"]["kind"],
        "verified"
    );
    let drift_c1 = feature_row(&api_tampered, "cap-dual-arch-release-pipeline");
    assert_eq!(
        drift_c1["single_truth"]["kind"], "unverified_live_drift",
        "{drift_c1}"
    );
    assert!(
        drift_c1["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("verify_chain refused")),
        "{drift_c1}"
    );
}

fn assert_split_refused(env: &ForkE2eEnv, parent_id: i64, bad_spec: &Value, tag: &str) {
    let mut adm = env.admin_client();
    let before_count: i64 = adm
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&env.mission_id],
        )
        .expect("task count")
        .get(0);

    let out = env.run_task_split(parent_id, bad_spec, tag);
    assert!(
        !out.status.success(),
        "split {tag} unexpectedly succeeded:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let after_count: i64 = adm
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&env.mission_id],
        )
        .expect("task count")
        .get(0);
    assert_eq!(
        after_count, before_count,
        "{tag} must persist 0 child tasks"
    );
    let p_state: String = adm
        .query_one(
            "select state from mission_tasks where id = $1",
            &[&parent_id],
        )
        .expect("parent state")
        .get(0);
    assert_eq!(p_state, "assigned", "{tag} must leave parent untouched");
    let p_leases: i64 = adm
        .query_one(
            "select count(*) from coord_leases where task = $1",
            &[&parent_id],
        )
        .expect("parent leases")
        .get(0);
    assert_eq!(p_leases, 2, "{tag} must preserve parent leases");
}

fn assert_depth_limit_enforcement(env: &ForkE2eEnv, parent_id: i64, inv: &Value, acc: &Value) {
    let split_d1 = env.run_task_split(
        parent_id,
        &json!({
            "parent_budget": 100,
            "children": [
                {
                    "goal": "scripts dir child",
                    "leases": [{"path": {"dir": "scripts"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 60
                },
                {
                    "goal": "clippy child",
                    "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 40
                }
            ]
        }),
        "depth-1",
    );
    assert!(split_d1.status.success(), "depth 1 split must pass");
    let d1_id =
        serde_json::from_slice::<Value>(&split_d1.stdout).expect("d1")["children"][0]["task"]
            .as_i64()
            .expect("d1 id");

    let split_d2 = env.run_task_split(
        d1_id,
        &json!({
            "children": [
                {
                    "goal": "release script leaf",
                    "leases": [{"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 30
                },
                {
                    "goal": "manifest script leaf",
                    "leases": [{"path": {"file": "scripts/fleet-build-manifest.sh"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 30
                }
            ]
        }),
        "depth-2",
    );
    assert!(split_d2.status.success(), "depth 2 split must pass");
    let d2_id =
        serde_json::from_slice::<Value>(&split_d2.stdout).expect("d2")["children"][0]["task"]
            .as_i64()
            .expect("d2 id");

    let mut adm = env.admin_client();
    let before: i64 = adm
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&env.mission_id],
        )
        .expect("count")
        .get(0);
    let split_d3 = env.run_task_split(
        d2_id,
        &json!({
            "children": [{
                "goal": "too deep",
                "leases": [{"path": {"file": "scripts/release-spawn.sh"}, "mode": "exclusive"}],
                "invariants": inv, "acceptance": acc, "budget": 10
            }]
        }),
        "depth-3",
    );
    assert!(!split_d3.status.success(), "depth 3 split must be refused");
    let d3_stderr = String::from_utf8_lossy(&split_d3.stderr);
    assert!(
        d3_stderr.contains("fission depth limit exceeded"),
        "expected depth limit error, got: {d3_stderr}"
    );
    let after: i64 = adm
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&env.mission_id],
        )
        .expect("count")
        .get(0);
    assert_eq!(after, before);
    let d2_state: String = adm
        .query_one("select state from mission_tasks where id = $1", &[&d2_id])
        .expect("d2 state")
        .get(0);
    assert_eq!(d2_state, "assigned");
}

#[test]
fn scenario_9c_cli_axiom2_negative_enforcement() {
    let env = ForkE2eEnv::new("s9c_axiom2");
    let leases = json!([
        {"path": {"dir": "scripts"}, "mode": "exclusive"},
        {"path": {"file": "clippy.toml"}, "mode": "exclusive"}
    ]);
    let parent_id = env.assign_contracted_parent("w-ax2-parent", &leases);
    let inv = json!([
        {"type": "leases_respected"},
        {"type": "no_build_time_code"}
    ]);
    let acc = json!([{"type": "check", "name": "clippy"}]);

    assert_split_refused(
        &env,
        parent_id,
        &json!({
            "parent_budget": 100,
            "children": [
                {
                    "goal": "overlap A",
                    "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 50
                },
                {
                    "goal": "overlap B",
                    "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 50
                }
            ]
        }),
        "overlap",
    );
    assert_split_refused(
        &env,
        parent_id,
        &json!({
            "parent_budget": 100,
            "children": [
                {
                    "goal": "over A",
                    "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 60
                },
                {
                    "goal": "over B",
                    "leases": [{"path": {"dir": "scripts"}, "mode": "exclusive"}],
                    "invariants": inv, "acceptance": acc, "budget": 50
                }
            ]
        }),
        "budget-overflow",
    );
    assert_split_refused(
        &env,
        parent_id,
        &json!({
            "parent_budget": 100,
            "children": [{
                "goal": "weak invariant",
                "leases": [{"path": {"file": "clippy.toml"}, "mode": "exclusive"}],
                "invariants": [{"type": "leases_respected"}],
                "acceptance": acc, "budget": 100
            }]
        }),
        "weak-invariant",
    );
    assert_depth_limit_enforcement(&env, parent_id, &inv, &acc);
}

fn run_integrate_once(env: &ForkE2eEnv, objective_json: &Value, reg_path: &Path) -> Output {
    env.store
        .resident_propose_in("rsi", "Objective resident", Some("workers"))
        .expect("propose rsi");
    env.store.resident_approve("rsi").expect("approve rsi");
    let scenarios_dir = env.base_dir.join("scenarios");
    fs::create_dir_all(&scenarios_dir).expect("scenarios dir");
    // The gate holds the check each objective's feature names, or the
    // dispatcher holds the objective (objectives::gaps).
    for check in ["check-clippy.sh", "check-tests.sh"] {
        fs::write(scenarios_dir.join(check), "#!/bin/sh\n").expect("gate check");
    }
    let backlog_dir = env.base_dir.join("backlog");
    fs::write(
        backlog_dir.join("001.json"),
        serde_json::to_vec_pretty(objective_json).expect("obj json"),
    )
    .expect("write objective 001.json");
    let objectives =
        json!({"backlog": backlog_dir.to_string_lossy(), "resident": "rsi", "workers": 4});
    env.store
        .mission_configure(
            env.mission_id,
            Some(&scenarios_dir.to_string_lossy()),
            "gate",
            None,
            Some(&objectives),
            &[],
        )
        .expect("configure integrate mission");

    let gate_sh = env.base_dir.join("gate.sh");
    fs::write(&gate_sh, "#!/usr/bin/env bash\nexit 0\n").expect("write gate.sh");
    let ws_str = env.ws_root.to_string_lossy().to_string();
    let gate_str = gate_sh.to_string_lossy().to_string();
    let reg_str = reg_path.to_string_lossy().to_string();
    env.run_spawn_env(
        &env.base_dir,
        &["integrate", "--once", "--root", &ws_str],
        None,
        &[
            ("SPAWN_GATE", &gate_str),
            ("SPAWN_INTEGRATE_WARM", "0"),
            ("SPAWN_FEATURE_SYNC", "0"),
            ("SPAWN_FEATURE_REGISTRY", &reg_str),
        ],
    )
}

fn verify_defined_objective_fanout() {
    use spawn_core::coord::{Acceptance, FileLockLease, Invariant, LeaseMode, LeasePath};

    let env = ForkE2eEnv::new("s10_defined");
    let s0 = source_main_oid(&env.source_git);
    let out = run_integrate_once(
        &env,
        &json!({
            "id": 1,
            "title": "Deliver workspace toolchain",
            "prompt": "Update workspace toolchain configuration.",
            "feature": "cap-workspace-toolchain"
        }),
        &registry_path(),
    );
    assert!(
        out.status.success(),
        "spawn integrate --once failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut adm = env.admin_client();
    let rows = adm
        .query(
            "select id from mission_tasks where mission_id = $1",
            &[&env.mission_id],
        )
        .expect("query tasks");
    assert_eq!(rows.len(), 1, "expected 1 assigned objective task");
    let task_id: i64 = rows[0].get(0);
    let held = env
        .store
        .task_contract_held(task_id)
        .expect("query contract")
        .expect("contracted objective must hold revision-1 TaskContract");
    assert_eq!(held.revision, 1);
    assert_eq!(held.contract.base.commit.as_str(), s0);
    assert_eq!(
        held.contract.acceptance.as_slice(),
        [Acceptance::Check {
            name: Text::new("clippy").expect("clippy")
        }]
    );
    assert!(
        held.contract
            .invariants
            .contains(&Invariant::LeasesRespected {})
    );
    assert!(
        held.contract
            .invariants
            .contains(&Invariant::NoBuildTimeCode {})
    );
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("clippy.toml").expect("clippy.toml")),
        mode: LeaseMode::Exclusive,
    }));
}

fn verify_undefined_objective_refusal() {
    let env = ForkE2eEnv::new("s10_undefined");
    let synth_reg = env.base_dir.join("synth-undef-registry.json");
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
            "features": [{
                "id": "cap-synthetic-undefined",
                "title": "Undefined",
                "kind": "capability",
                "summary": "Lacks verification",
                "files": ["clippy.toml"]
            }]
        }))
        .expect("synth reg json"),
    )
    .expect("write synth reg");
    let out = run_integrate_once(
        &env,
        &json!({
            "id": 1,
            "title": "Deliver undefined feature",
            "prompt": "Should fail closed.",
            "feature": "cap-synthetic-undefined"
        }),
        &synth_reg,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("undefined feature"),
        "expected undefined feature error on stderr, got: {stderr}"
    );
    let mut adm = env.admin_client();
    let task_count: i64 = adm
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&env.mission_id],
        )
        .expect("task count")
        .get(0);
    assert_eq!(task_count, 0, "0 tasks persisted for undefined feature");
    let contract_count: i64 = adm
        .query_one("select count(*) from coord_contracts", &[])
        .expect("contract count")
        .get(0);
    assert_eq!(
        contract_count, 0,
        "0 contracts persisted for undefined feature"
    );
}

#[test]
fn scenario_10_autonomous_contracted_objective_fanout_e2e() {
    verify_defined_objective_fanout();
    verify_undefined_objective_refusal();
}

//! Host-level integration tests for [`LocalTranscriptArchive`] and [`CollectorMaskConfig`].

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use spawn_core::bridge::{Bridge, BridgeConfig, TickReport, transcript_path};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::{ENGINE, EventKind, GlobalPosition, NewEvent};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
    WorkspaceId,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{ArchiveMask, CommandQueue, EventLog, TerminalHost, TranscriptArchive};
use spawn_core::time::{ManualClock, Timestamp};
use spawn_core::transcripts::{ArchiveProgress, settling};
use spawn_host::archive_mask::{CollectorMask, loop_roots};
use spawn_host::home::Home;
use spawn_host::{CollectorMaskConfig, LocalTranscriptArchive, Scratch, TRANSCRIPT_DIRECTORY};

const READY: &str = "❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
const TOKEN: &str = "made-up/token+0123456789abcdef";
const LINKED: &str = "made-up/linked=4242424242";
const LEAF: &str = "made-up-json-leaf-5555666677";
const SECRET_ONE: &str = "made-up-host-token-0123456789";
const SECRET_TWO: &str = "made-up-host-token-9876543210";

const STAND_IN_TOOL: &str = r#"
import json, os
here = os.path.dirname(os.path.abspath(__file__))
spec = json.load(open(os.path.join(here, "spec.json")))
out = {
    "sources": [],
    "entries": spec.get("entries", []),
    "missing": spec.get("missing", []),
    "unreadable": spec.get("unreadable", []),
    "accepted_paths": spec.get("accepted_paths", []),
    "watch": [],
    "probe": [],
}
for path in spec.get("sources", []):
    with open(path, "rb") as f:
        st = os.fstat(f.fileno())
        f.read()
    src = {
        "path": path,
        "size": st.st_size,
        "mtime_ns": st.st_mtime_ns,
        "dev": st.st_dev,
        "ino": st.st_ino,
        "ctime_ns": st.st_ctime_ns,
    }
    if spec.get("old"):
        del src["ctime_ns"]
    out["sources"].append(src)
for path in spec.get("watch", []):
    mtime = os.stat(path).st_mtime_ns if os.path.exists(path) else None
    out["watch"].append({"path": path, "mtime_ns": mtime})
for path in spec.get("probe", []):
    out["probe"].append({"path": path, "exists": os.path.exists(path)})
with open(os.path.join(here, "runs"), "a") as f:
    f.write("run\n")
print(json.dumps(out))
"#;

fn shown(path: &Path) -> String {
    path.display().to_string()
}

fn setup_store() -> (Arc<MemoryStore>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    for cmd in 1..=8 {
        let term = TerminalName::for_execution(&ExecutionId::for_command(CommandId(cmd)));
        store.set_pane(&term, READY);
    }
    (store, clock)
}

fn submit(store: &MemoryStore, key: &str, action: CommandAction) {
    store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: AgentId::new("agent_one").expect("agent"),
                session_id: SessionId::new("session_one").expect("session"),
                idempotency_key: IdempotencyKey::new(key).expect("key"),
                action,
            },
        )
        .expect("submit");
}

fn start_cmd(prompt: &str) -> CommandAction {
    CommandAction::Start {
        engine: ENGINE.to_string(),
        prompt: prompt.to_string(),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: None,
    }
}

fn resume_cmd(prompt: &str) -> CommandAction {
    CommandAction::Resume {
        prompt: Some(prompt.to_string()),
        model: None,
    }
}

fn tick(bridge: &mut Bridge, store: &MemoryStore) -> TickReport {
    let mut total = TickReport::default();
    for attempt in 0..1_024 {
        let mut report = bridge.tick().expect("tick");
        total.commands += report.commands;
        total.warnings.append(&mut report.warnings);
        total.notes.append(&mut report.notes);
        if report.commands == 0 {
            return total;
        }
        store.expire_leases();
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    panic!("commands did not settle within 1,024 ticks");
}

fn events(store: &MemoryStore) -> Vec<NewEvent> {
    store
        .read_global(GlobalPosition(0), 500)
        .expect("read_global")
        .into_iter()
        .map(|record| record.event)
        .collect()
}

fn latest_transcript(store: &MemoryStore) -> (WorkspaceId, String, String) {
    let evs = events(store);
    let native = evs
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::NativeSessionStarted {
                native_session_id, ..
            } => Some(native_session_id.clone()),
            _ => None,
        })
        .expect("native session");
    let workspace = evs
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::ExecutionStarted { workspace, .. } => Some(workspace.clone()),
            _ => None,
        })
        .expect("execution");
    let path = transcript_path(
        &BridgeConfig::new("tester").claude_projects,
        &workspace,
        &native,
    );
    (workspace, native, path)
}

fn user_line(uuid: &str, text: &str) -> String {
    format!(
        "{{\"type\":\"user\",\"uuid\":\"{uuid}\",\"timestamp\":\"2026-10-01T00:00:00.000Z\",\
         \"message\":{{\"content\":\"{text}\"}}}}\n"
    )
}

fn write_stand_in(dir: &Path) -> PathBuf {
    let tool = dir.join("locations.py");
    fs::write(&tool, STAND_IN_TOOL).expect("write stand-in tool");
    tool
}

fn tool_runs(dir: &Path) -> usize {
    fs::read_to_string(dir.join("runs")).map_or(0, |text| text.lines().count())
}

#[test]
fn local_transcript_archive_contract_progress_and_path_safety() {
    let scratch = Scratch::new("host-transcript-contract");
    let archive_root = scratch.join(TRANSCRIPT_DIRECTORY);
    let sources_root = scratch.join(".transcripts-sources");
    let archive = LocalTranscriptArchive::new(&archive_root);

    spawn_core::contract::transcript_archive("local", &archive);
    let agent = AgentId::new("agent_local").expect("agent");
    let native = "0b7c1d2e-0000-4000-8000-000000000001";
    assert!(
        archive_root
            .join("agent_local")
            .join(format!("{native}.jsonl"))
            .is_file()
    );
    assert!(
        archive_root
            .join("agent_local")
            .join(format!("{native}.1.jsonl"))
            .is_file()
    );
    assert!(
        sources_root
            .join("agent_local")
            .join(format!("{native}.0.json"))
            .is_file()
    );

    // Non-plain native IDs are rejected before touching disk.
    assert!(archive.append(&agent, "../escape", 0, 0, b"x").is_err());
    assert!(archive.read(&agent, "../escape", 0, 0, 16).is_err());
    assert!(archive.copies(&agent, "../escape").is_err());
    assert!(archive.source(&agent, "../escape", 0).is_err());

    // Symlinks inside the archive tree are refused by `Beneath`.
    let outside = scratch.join("outside.jsonl");
    fs::write(&outside, b"secret\n").expect("outside");
    let sym = archive_root.join("agent_local").join("linked.jsonl");
    std::os::unix::fs::symlink(&outside, &sym).expect("symlink");
    assert!(archive.read(&agent, "linked", 0, 0, 64).is_err());
    assert!(archive.append(&agent, "linked", 0, 0, b"x").is_err());

    // Sidecar progress persistence, sorting, corrupt-JSON filtering, and settling().
    let prog_scratch = Scratch::new("host-transcript-progress");
    let prog_archive = LocalTranscriptArchive::new(prog_scratch.join(TRANSCRIPT_DIRECTORY));
    assert!(prog_archive.progress().expect("empty progress").is_empty());

    let mut rec = ArchiveProgress {
        agent: agent.clone(),
        native: native.to_string(),
        session: SessionId::new("session_local").expect("session"),
        execution: ExecutionId::new("exec_1").expect("exec"),
        workspace: WorkspaceId::new("w:/w").expect("ws"),
        live: true,
        known_ms: 100,
        archived: Some(16),
        behind_ms: Some(50),
    };
    prog_archive
        .put_progress(&rec, false)
        .expect("put_progress non-durable");
    rec.live = false;
    rec.behind_ms = Some(60);
    rec.archived = Some(32);
    prog_archive
        .put_progress(&rec, true)
        .expect("put_progress durable");

    let mut bad_rec = rec.clone();
    bad_rec.native = "../escape".to_string();
    assert!(prog_archive.put_progress(&bad_rec, false).is_err());

    let prog_dir = prog_scratch.join(".transcripts-progress/agent_local");
    assert!(prog_dir.join(format!("{native}.json")).is_file());
    assert!(!prog_scratch.join(TRANSCRIPT_DIRECTORY).exists());
    fs::write(prog_dir.join("corrupt.json"), b"{").expect("corrupt json");
    fs::write(prog_dir.join(".hidden.json"), rec.to_json()).expect("dotfile json");

    let recs = prog_archive.progress().expect("read progress");
    assert_eq!(recs, vec![rec]);
    assert!(settling(&recs, 70));
    assert!(!settling(&recs, 50));
}

struct MaskFixture {
    scratch: Scratch,
    ws_root: PathBuf,
    projects_root: PathBuf,
    cred: PathBuf,
    doc: PathBuf,
    watch_dir: PathBuf,
    probe_path: PathBuf,
    link_line: String,
    tool: PathBuf,
}

impl MaskFixture {
    fn new() -> Self {
        let scratch = Scratch::new("host-mask-config");
        let (ws_root, projects_root, cred_dir, watch_dir) = (
            scratch.join("ws"),
            scratch.join("projects"),
            scratch.join("cred"),
            scratch.join("watch"),
        );
        for dir in [&ws_root, &projects_root, &cred_dir, &watch_dir] {
            fs::create_dir_all(dir).expect("mkdir");
        }
        let tool = write_stand_in(&scratch);
        let cred = cred_dir.join("spawn.env");
        let encoded = LINKED.replace('/', "%2F").replace('=', "%3D");
        let link_line = format!("LINK=https://h/?k={encoded}");
        fs::write(
            &cred,
            format!("NOTE=x\rAPI_TOKEN={TOKEN}\n{link_line}\nDB=postgres://bb:mUp5x@h/d\n"),
        )
        .expect("cred");
        let doc = cred_dir.join("creds.json");
        fs::write(
            &doc,
            json!({"zeta": {"token": LEAF}, "alpha": 1}).to_string(),
        )
        .expect("doc");
        let probe_path = watch_dir.join("marker.claude");
        let fx = Self {
            scratch,
            ws_root,
            projects_root,
            cred,
            doc,
            watch_dir,
            probe_path,
            link_line,
            tool,
        };
        fx.write_spec(&json!({}));
        fx
    }

    fn write_spec(&self, extra: &Value) {
        let at = self.link_line.find("?k=").expect("k") + 3;
        let mut base = json!({
            "sources": [shown(&self.cred), shown(&self.doc)],
            "entries": [
                {"path": shown(&self.cred), "line": 1, "ptr": null, "t": "raw",
                 "span": [10, 10 + TOKEN.len()], "name": "spawn.env:API_TOKEN"},
                {"path": shown(&self.cred), "line": 2, "ptr": null, "t": "pct",
                 "span": [at, self.link_line.len()], "sub": [0, LINKED.len()],
                 "name": "spawn.env:LINK"},
                {"path": shown(&self.cred), "line": 3, "ptr": null, "t": "short", "form": "pair",
                 "pre": "", "post": "@",
                 "user": {"t": "raw", "span": [14, 16]}, "pw": {"t": "raw", "span": [17, 22]},
                 "name": "spawn.env:DB"},
                {"path": shown(&self.doc), "line": null, "ptr": [1, 0], "t": "raw",
                 "span": [0, LEAF.len()], "name": "creds.json:token"},
            ],
            "watch": [shown(&self.watch_dir)],
            "probe": [shown(&self.probe_path)],
        });
        for (k, v) in extra.as_object().expect("object") {
            base[k] = v.clone();
        }
        fs::write(self.scratch.join("spec.json"), base.to_string()).expect("spec");
    }

    fn assert_sandbox_required(&self) {
        let refused_cfg = CollectorMaskConfig {
            tool: Some(self.tool.clone()),
            sandbox: None,
        };
        let (refused, no_stand_in) =
            CollectorMask::from_config(std::slice::from_ref(&self.ws_root), &refused_cfg);
        assert!(no_stand_in.is_none());
        assert!(
            refused
                .preflight()
                .unwrap_err()
                .contains("SPAWN_GATE_SANDBOX=1")
        );
        assert!(
            refused
                .mask()
                .err()
                .expect("refused")
                .contains("SPAWN_GATE_SANDBOX=1")
        );
    }

    fn assert_fail_closed(&self, cfg: &CollectorMaskConfig) {
        for bad in [
            json!({"sources": [], "entries": [], "missing": [shown(&self.cred)]}),
            json!({"sources": [], "entries": [], "unreadable": [shown(&self.cred)]}),
            json!({"sources": [shown(&self.cred)], "entries": [], "old": true}),
            json!({"sources": [shown(&self.cred)], "entries": [
                {"path": shown(&self.cred), "line": 1, "ptr": null, "t": "raw",
                 "span": [10, 999], "name": "spawn.env:API_TOKEN"}
            ]}),
        ] {
            self.write_spec(&bad);
            let (bad_source, _) =
                CollectorMask::from_config(std::slice::from_ref(&self.ws_root), cfg);
            let err = bad_source.mask().err().expect("error");
            assert!(err.contains(&shown(&self.cred)), "{err}");
            assert!(!err.contains("made-up"), "{err}");
        }
    }
}

#[test]
fn collector_mask_config_sandbox_preflight_places_and_stamp_invalidation() {
    let fx = MaskFixture::new();
    fx.assert_sandbox_required();

    let cfg = CollectorMaskConfig {
        tool: Some(fx.tool.clone()),
        sandbox: Some("1".to_string()),
    };
    let (source, stand_in) =
        CollectorMask::from_config(&[fx.ws_root.clone(), fx.projects_root.clone()], &cfg);
    let stand_in = stand_in.expect("stand-in");
    let said = stand_in.said();
    assert!(said.contains(&shown(&fx.tool)) && said.contains(&shown(&fx.ws_root)));
    assert!(said.contains(&shown(&fx.projects_root)));
    source.preflight().expect("preflight");
    let pinned = loop_roots(
        Some(&stand_in),
        &fx.ws_root,
        &fx.projects_root,
        &Home::of_account(),
    )
    .expect("loop_roots");
    assert!(pinned.projects.is_some());

    let first = source.mask().expect("first mask");
    assert_eq!(tool_runs(&fx.scratch), 1);
    assert!(Arc::ptr_eq(&first, &source.mask().expect("cached mask")));
    assert_eq!(tool_runs(&fx.scratch), 1);
    assert!(source.current(&first));

    let sample = format!(
        "tok={TOKEN} pct={} link={LINKED} leaf={LEAF} db=postgres://bb:mUp5x@127.0.0.1/d",
        TOKEN.replace('/', "%2F").replace('+', "%2B")
    );
    let redacted = first.text(&sample);
    for marker in [
        "spawn.env:API_TOKEN",
        "spawn.env:LINK",
        "spawn.env:DB",
        "creds.json:token",
    ] {
        assert!(
            redacted.contains(&format!("[REDACTED:{marker}]")),
            "{marker}: {redacted}"
        );
    }
    assert!(
        !redacted.contains("made-up") && !redacted.contains("mUp5x"),
        "{redacted}"
    );

    // Same-size rewrite with mtime restored: ctime_ns change invalidates mask.
    let old_mtime = fs::metadata(&fx.cred)
        .expect("stat")
        .modified()
        .expect("mtime");
    let rotated = TOKEN.replace('0', "9");
    fs::write(
        &fx.cred,
        format!(
            "NOTE=x\rAPI_TOKEN={rotated}\n{}\nDB=postgres://bb:mUp5x@h/d\n",
            fx.link_line
        ),
    )
    .expect("rewrite");
    File::options()
        .write(true)
        .open(&fx.cred)
        .and_then(|f| f.set_modified(old_mtime))
        .expect("restore mtime");
    assert!(!source.current(&first));
    let second = source.mask().expect("rebuilt mask");
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(tool_runs(&fx.scratch), 2);
    assert!(
        second
            .text(&rotated)
            .contains("[REDACTED:spawn.env:API_TOKEN]")
    );

    // Watch directory mutation and probe path appearance both invalidate and rebuild.
    fs::write(fx.watch_dir.join("note.txt"), "changed").expect("watch change");
    assert!(!source.current(&second));
    let third = source.mask().expect("watch rebuild");
    assert_eq!(tool_runs(&fx.scratch), 3);

    fs::write(&fx.probe_path, "present").expect("probe change");
    assert!(!source.current(&third));
    let _fourth = source.mask().expect("probe rebuild");
    assert_eq!(tool_runs(&fx.scratch), 4);

    fx.assert_fail_closed(&cfg);
}

#[test]
fn bridge_end_to_end_local_archive_rotation_progress_and_unmasked_restore() {
    let scratch = Scratch::new("host-bridge-unmasked");
    let ws_root = scratch.join("ws");
    fs::create_dir_all(&ws_root).expect("ws");
    let archive_root = ws_root.join(TRANSCRIPT_DIRECTORY);
    let archive = LocalTranscriptArchive::new(&archive_root);

    let (store, _clock) = setup_store();
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_transcript_archive(Arc::new(archive.clone()));

    submit(&store, "start", start_cmd("begin"));
    tick(&mut bridge, &store);
    let (_ws, native, path) = latest_transcript(&store);
    let agent = AgentId::new("agent_one").expect("agent");

    // Write > 4096 bytes so OVERLAP tail SHA-256 verification runs across passes.
    let l1 = user_line("u1", "hello host archive");
    let l2 = user_line("u2", &"x".repeat(4500));
    let copy0_expected = format!("{l1}{l2}");
    store.append_file(&path, &copy0_expected);
    tick(&mut bridge, &store);

    let copy0_file = archive_root
        .join("agent_one")
        .join(format!("{native}.jsonl"));
    assert_eq!(
        fs::read(&copy0_file).expect("copy 0 on disk"),
        copy0_expected.as_bytes()
    );
    let len0 = u64::try_from(copy0_expected.len()).expect("len0");
    let src0 = archive
        .source(&agent, &native, 0)
        .expect("source 0")
        .expect("present");
    assert_eq!(
        (src0.archive_length, src0.source_offset, src0.masked),
        (len0, len0, false)
    );
    let progress = archive.progress().expect("progress");
    assert_eq!(progress.len(), 1);
    assert_eq!(
        (progress[0].archived, progress[0].behind_ms),
        (Some(len0), None)
    );

    // Diverge/replace source file -> rotates to copy 1 on disk while preserving copy 0.
    let l3 = user_line("u3", "rotated line");
    store.replace_file(&path, l3.as_bytes());
    tick(&mut bridge, &store);

    let copy1_file = archive_root
        .join("agent_one")
        .join(format!("{native}.1.jsonl"));
    assert_eq!(
        fs::read(&copy0_file).expect("copy 0 preserved"),
        copy0_expected.as_bytes()
    );
    assert_eq!(
        fs::read(&copy1_file).expect("copy 1 on disk"),
        l3.as_bytes()
    );
    assert!(
        ws_root
            .join(".transcripts-sources/agent_one")
            .join(format!("{native}.1.json"))
            .is_file()
    );
    assert_eq!(
        archive.copies(&agent, &native).expect("copies"),
        vec![len0, u64::try_from(l3.len()).expect("len3")]
    );

    // Stop, remove live transcript, resume -> restores joined content into resumed workspace.
    submit(&store, "stop_1", CommandAction::Stop {});
    tick(&mut bridge, &store);
    store.remove_file(&path);
    submit(&store, "resume_1", resume_cmd("go on"));
    tick(&mut bridge, &store);

    let (resumed_ws, resumed_native, resumed_path) = latest_transcript(&store);
    assert_eq!(resumed_native, native);
    assert_ne!(resumed_path, path);
    let restored = store
        .read_from(&resumed_ws, &resumed_path, 0)
        .expect("read")
        .expect("restored");
    let joined_expected = [copy0_expected.as_bytes(), l3.as_bytes()].concat();
    assert_eq!(restored, joined_expected);

    let l4 = user_line("u4", "after restore");
    store.append_file(&resumed_path, &l4);
    tick(&mut bridge, &store);
    assert_eq!(archive.copies(&agent, &native).expect("copies").len(), 2);
    let updated_progress = archive.progress().expect("updated progress");
    assert_eq!(
        updated_progress[0].archived,
        Some(u64::try_from(joined_expected.len() + l4.len()).expect("total len"))
    );
}

fn setup_masked_bridge(
    scratch: &Path,
) -> (
    PathBuf,
    PathBuf,
    Arc<MemoryStore>,
    Bridge,
    LocalTranscriptArchive,
) {
    let ws_root = scratch.join("ws");
    let projects_root = scratch.join("projects");
    fs::create_dir_all(&ws_root).expect("ws");
    fs::create_dir_all(&projects_root).expect("projects");

    let cred = scratch.join("spawn.env");
    fs::write(&cred, format!("API_TOKEN={SECRET_ONE}\n")).expect("cred");
    let tool = write_stand_in(scratch);
    fs::write(
        scratch.join("spec.json"),
        json!({
            "sources": [shown(&cred)],
            "entries": [{
                "path": shown(&cred),
                "line": 0,
                "ptr": null,
                "t": "raw",
                "span": [10, 10 + SECRET_ONE.len()],
                "name": "spawn.env:API_TOKEN"
            }],
        })
        .to_string(),
    )
    .expect("spec");

    let cfg = CollectorMaskConfig {
        tool: Some(tool),
        sandbox: Some("1".to_string()),
    };
    let (mask, stand_in) =
        CollectorMask::from_config(&[ws_root.clone(), projects_root.clone()], &cfg);
    assert!(stand_in.is_some());
    mask.preflight().expect("preflight");
    let pinned = loop_roots(
        stand_in.as_ref(),
        &ws_root,
        &projects_root,
        &Home::of_account(),
    )
    .expect("loop_roots");
    let archive = LocalTranscriptArchive::for_loop(pinned.workspace);
    let (store, _clock) = setup_store();
    let bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_transcript_archive(Arc::new(archive.clone()))
    .with_archive_mask(Arc::new(mask));
    (ws_root, cred, store, bridge, archive)
}

#[test]
fn bridge_end_to_end_collector_mask_archive_rotation_and_masked_restore() {
    let scratch = Scratch::new("host-bridge-masked");
    let (ws_root, cred, store, mut bridge, archive) = setup_masked_bridge(&scratch);

    submit(&store, "start", start_cmd("begin"));
    tick(&mut bridge, &store);
    let (_ws, native, path) = latest_transcript(&store);
    let agent = AgentId::new("agent_one").expect("agent");

    // Complete line + half-line: half-line waits until newline while secret is masked on disk.
    let line1 = user_line("u1", &format!("token={SECRET_ONE}"));
    let line2_head =
        "{\"type\":\"user\",\"uuid\":\"u2\",\"message\":{\"content\":\"made-up-host-tok";
    let line2_tail = "en-0123456789\"}}\n";
    store.append_file(&path, &format!("{line1}{line2_head}"));
    tick(&mut bridge, &store);

    let copy0_file = ws_root
        .join(".transcripts/agent_one")
        .join(format!("{native}.jsonl"));
    let disk0 = fs::read_to_string(&copy0_file).expect("disk copy 0");
    assert!(disk0.contains("[REDACTED:spawn.env:API_TOKEN]"), "{disk0}");
    assert!(
        !disk0.contains(SECRET_ONE) && !disk0.contains("u2"),
        "{disk0}"
    );

    store.append_file(&path, line2_tail);
    tick(&mut bridge, &store);
    let disk1 = fs::read_to_string(&copy0_file).expect("disk copy 0 complete");
    assert!(
        disk1.contains("u2") && !disk1.contains(SECRET_ONE),
        "{disk1}"
    );
    let src0 = archive
        .source(&agent, &native, 0)
        .expect("source 0")
        .expect("present");
    let live_len = u64::try_from(line1.len() + line2_head.len() + line2_tail.len()).expect("len");
    assert!(src0.masked);
    assert_eq!(src0.source_offset, live_len);
    assert_ne!(src0.archive_length, src0.source_offset);

    // Rotate secret on disk: CollectorMask detects stamp change in mask() and rebuilds.
    fs::write(&cred, format!("API_TOKEN={SECRET_TWO}\n")).expect("rotate secret");
    let line3 = user_line("u3", &format!("rotated={SECRET_TWO}"));
    store.append_file(&path, &line3);
    tick(&mut bridge, &store);

    let disk2 = fs::read_to_string(&copy0_file).expect("disk copy 0 after rotation");
    assert!(disk2.contains("u3"), "{disk2}");
    assert!(
        !disk2.contains(SECRET_ONE) && !disk2.contains(SECRET_TWO),
        "{disk2}"
    );
    assert_eq!(tool_runs(&scratch), 2);

    // Replace live file to rotate archive to copy 1; present target is never overwritten.
    let tail_line = user_line("u_tail", "plain");
    store.replace_file(&path, tail_line.as_bytes());
    tick(&mut bridge, &store);
    assert_eq!(archive.copies(&agent, &native).expect("copies").len(), 2);

    submit(&store, "stop_1", CommandAction::Stop {});
    tick(&mut bridge, &store);
    let ws2 = WorkspaceId::new("2:/workspaces/2").expect("ws2");
    let ws2_path = transcript_path(&BridgeConfig::new("tester").claude_projects, &ws2, &native);
    store.replace_file(&ws2_path, tail_line.as_bytes());
    submit(&store, "resume_present", resume_cmd("keep present"));
    let present_report = tick(&mut bridge, &store);
    assert!(
        present_report
            .warnings
            .iter()
            .any(|w| w.contains("was not restored from the transcript archive")),
        "{:?}",
        present_report.warnings
    );
    assert_eq!(
        store
            .read_from(&ws2, &ws2_path, 0)
            .expect("read")
            .expect("present"),
        tail_line.as_bytes()
    );

    // Missing live file on resume -> restored from masked archive without leaking secrets.
    submit(&store, "stop_2", CommandAction::Stop {});
    tick(&mut bridge, &store);
    submit(&store, "resume_missing", resume_cmd("restore missing"));
    tick(&mut bridge, &store);

    let (ws3, resumed_native, ws3_path) = latest_transcript(&store);
    assert_eq!(resumed_native, native);
    let restored = String::from_utf8(
        store
            .read_from(&ws3, &ws3_path, 0)
            .expect("read")
            .expect("restored"),
    )
    .expect("utf-8");
    assert!(
        restored.contains("[REDACTED:spawn.env:API_TOKEN]"),
        "{restored}"
    );
    assert!(restored.contains("u_tail"), "{restored}");
    assert!(
        !restored.contains(SECRET_ONE) && !restored.contains(SECRET_TWO),
        "{restored}"
    );
}

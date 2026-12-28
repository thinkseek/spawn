#![cfg(test)]

//! Contract matrices for context materialization, context packs, bounded stubs, and L1 mounts.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use spawn_cas::{Digest, Tree, TreeEntry, TreeEntryKind};
use spawn_core::command::CommandAction;
use spawn_core::coord::{
    Canonical, FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath, RepoPath, Sha256,
    Text,
};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::EventLog;
use spawn_host::{CasMerkleStore, D6RefKind, PublishRequest, PublishedSnapshot};

use super::super::REPORT;
use super::super::before_send::prepare;
use super::super::binding::{opened, revival_header};
use super::super::context_files::{PIN_GRACE, materialize, referenced, sweep_pins, write_held};
use super::super::context_pack::{
    CONTRACT, ContextPack, FEATURE_SLICE, MANIFEST, MEMORY, MEMORY_TOKENS, PACK_VERSION, Record,
    ResidentMemory, feature_slice, pack_cap, record_entry, unpack, ustar,
};
use super::super::mounts::{Mount, Mounts};
use super::super::prompts::{
    CREDENTIALS_LINE, PROCESSES_LINE, resume_prompt, task_prompt, task_prompt_with, typed,
};
use super::super::reports::{delivery_mark, mark_delivery};
use super::super::stub::{
    CONTRACT_FILE, HANDOFF, STUB_CAP, binding, claimed_binding, record_file, stub,
};
use super::{
    Db, Scratch, bare, bundle, cas_store, collect_mounted, contract_in, contracted, delivered_task,
    held, start_action, stored, task, work,
};
use crate::dispatch::Order;
use crate::sources::PostgresRefLedger;

const GOLDEN_PACKET: &[u8] =
    include_bytes!("../../../../spawn-core/testdata/context-v1/handoff-packet.ctx");

fn packet(task: i64) -> (Sha256, HandoffPacket) {
    let mut p = HandoffPacket::decode(GOLDEN_PACKET).unwrap();
    p.task = task;
    (p.digest().unwrap(), p)
}

#[test]
fn context_materialization_pin_sweep_and_unmounted_start_contract() {
    let s = Scratch::new("ctx-mat");
    let cas = cas_store(&s);
    let h1 = stored(&cas, 612, "one");
    let row = contracted(612, TaskState::Delivered, h1.clone());
    let ws = s.0.join("agent_worker_612");
    std::fs::create_dir_all(&ws).unwrap();

    // Materialize writes canonical contract + records; idempotent; replaces symlink without following
    materialize(&ws, &row, &cas, None).unwrap();
    let contract_bytes = std::fs::read(ws.join(CONTRACT_FILE)).unwrap();
    assert_eq!(Sha256::of(&contract_bytes), h1.digest);
    assert_eq!(
        std::fs::read(ws.join(record_file(&h1.digest))).unwrap(),
        contract_bytes
    );
    for d in referenced(&h1) {
        assert_eq!(
            Sha256::of(&std::fs::read(ws.join(record_file(&d))).unwrap()),
            d
        );
    }
    let mt = std::fs::metadata(ws.join(CONTRACT_FILE))
        .unwrap()
        .modified()
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    materialize(&ws, &row, &cas, None).unwrap();
    assert_eq!(
        mt,
        std::fs::metadata(ws.join(CONTRACT_FILE))
            .unwrap()
            .modified()
            .unwrap()
    );

    let outside = s.0.join("outside");
    std::fs::write(&outside, b"keep").unwrap();
    std::fs::remove_file(ws.join(CONTRACT_FILE)).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join(CONTRACT_FILE)).unwrap();
    materialize(&ws, &row, &cas, None).unwrap();
    assert_eq!(
        (
            std::fs::read(&outside).unwrap(),
            std::fs::read(ws.join(CONTRACT_FILE)).unwrap()
        ),
        (b"keep".to_vec(), contract_bytes)
    );

    // Forged digest, wrong task id, or missing store record write nothing
    let ws2 = s.0.join("agent_refused");
    std::fs::create_dir_all(&ws2).unwrap();
    let mut forged = stored(&cas, 612, "forged");
    forged.digest = Sha256::of(b"other");
    assert!(
        materialize(
            &ws2,
            &contracted(612, TaskState::Delivered, forged),
            &cas,
            None
        )
        .is_err()
    );
    assert!(
        materialize(
            &ws2,
            &contracted(613, TaskState::Delivered, stored(&cas, 612, "o")),
            &cas,
            None
        )
        .is_err()
    );
    assert!(
        materialize(
            &ws2,
            &contracted(612, TaskState::Delivered, held(612, None)),
            &cas,
            None
        )
        .unwrap_err()
        .contains("does not hold")
    );
    assert!(!ws2.join(CONTRACT_FILE).exists());
}

#[test]
fn context_prepare_held_overwrite_and_pin_sweep_contract() {
    let s = Scratch::new("ctx-prep");
    let cas = cas_store(&s);
    // Queued sibling never overwrites held resident context; prepare writes on delivery or holds on error/missing store
    let (ha, hb) = (stored(&cas, 1, "a"), stored(&cas, 2, "b"));
    let (del, que) = (
        contracted(1, TaskState::Delivered, ha.clone()),
        contracted(2, TaskState::Assigned, hb.clone()),
    );
    let rws = s.0.join(&del.agent_id);
    std::fs::create_dir_all(&rws).unwrap();
    let both = work(vec![del.clone(), que]);
    assert!(write_held(None, &both, &bare(&s.0), Ok(&cas)).is_empty());
    assert_eq!(contract_in(&rws), ha.digest);

    let mut action = CommandAction::Input {
        text: "typed".into(),
        tags: vec![],
    };
    assert_eq!(
        prepare(
            None,
            &both,
            Some(2),
            &mut action,
            0,
            &Mount::At(rws.clone()),
            || Ok(cas_store(&s))
        )
        .unwrap()
        .as_deref(),
        Some("deliver: task #2 context written")
    );
    assert_eq!(contract_in(&rws), hb.digest);
    assert!(
        matches!(&action, CommandAction::Input { text, .. } if text.len() <= STUB_CAP && text.contains(&hb.digest.to_string()))
    );

    // Two held at once -> refuses overwrite; blocked dir -> holds delivery; unmounted start checks CAS
    let mut del2 = del;
    del2.id = 3;
    assert!(
        write_held(
            None,
            &work(vec![del2, contracted(1, TaskState::Revise, ha)]),
            &bare(&s.0),
            Ok(&cas)
        )[0]
        .contains("no context written")
    );
    assert_eq!(contract_in(&rws), hb.digest);

    let blk = s.0.join("blocked_ws");
    std::fs::create_dir_all(blk.join(".spawn")).unwrap();
    std::fs::write(blk.join(".spawn/context"), b"blocker").unwrap();
    let mut act_blk = CommandAction::Input {
        text: "typed".into(),
        tags: vec![],
    };
    assert!(
        prepare(
            None,
            &work(vec![contracted(
                7,
                TaskState::Assigned,
                stored(&cas, 7, "7")
            )]),
            Some(7),
            &mut act_blk,
            0,
            &Mount::At(blk.clone()),
            || Ok(cas_store(&s))
        )
        .is_err()
    );
    assert!(matches!(&act_blk, CommandAction::Input { text, .. } if text == "typed"));
    assert_eq!(
        prepare(
            None,
            &work(vec![contracted(
                7,
                TaskState::Assigned,
                stored(&cas, 7, "7")
            )]),
            Some(7),
            &mut act_blk,
            0,
            &Mount::At(blk),
            || Err("no store".into())
        ),
        Err("no store".into())
    );
}

#[test]
fn context_unmounted_start_and_pin_sweep_contract() {
    let s = Scratch::new("ctx-pin");
    let cas = cas_store(&s);
    let mut st_act = start_action("brief");
    assert!(
        prepare(
            None,
            &work(vec![contracted(7, TaskState::Assigned, held(7, None))]),
            Some(7),
            &mut st_act,
            0,
            &Mount::Absent,
            || Ok(cas_store(&s))
        )
        .unwrap_err()
        .contains("does not hold")
    );
    assert_eq!(st_act, start_action("brief"));
    let whole = stored(&cas, 7, "seven");
    assert_eq!(
        prepare(
            None,
            &work(vec![contracted(7, TaskState::Assigned, whole.clone())]),
            Some(7),
            &mut st_act,
            0,
            &Mount::Absent,
            || Ok(cas_store(&s))
        ),
        Ok(None)
    );
    assert!(
        matches!(&st_act, CommandAction::Start { prompt, .. } if prompt.len() <= STUB_CAP && prompt.contains(&whole.digest.to_string()))
    );

    // Pin sweep keeps open & accepted-gated tasks, unpins aged closed task
    let d_pin = cas.put_bytes(b"spawn-context-v1\n{}").unwrap();
    for t in [1, 2, 3] {
        cas.pin_task(t, &[d_pin]).unwrap();
    }
    let mut acc_g = task(2, TaskState::Accepted, "ephemeral");
    acc_g.gated = true;
    let open_tasks = vec![task(1, TaskState::Delivered, "ephemeral"), acc_g];
    let now = SystemTime::now();
    assert!(sweep_pins(&cas, &open_tasks, now).is_empty());
    assert_eq!(
        sweep_pins(&cas, &open_tasks, now + PIN_GRACE + Duration::from_secs(1)),
        ["deliver: task #3 is closed: its context records are unpinned"]
    );
    assert_eq!(
        cas.pinned_tasks()
            .unwrap()
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn context_pack_ustar_memory_feature_slice_and_bounds_contract() {
    let s = Scratch::new("ctx-pack");
    let cas = cas_store(&s);

    // 1. Contracted pack + bundle records (facts, decisions, protected list; goal excluded; missing/corrupt refused)
    let fact = cas.put_bytes(b"spawn-context-v1\n{\"fact\":1}").unwrap();
    let dec = cas
        .put_bytes(b"spawn-context-v1\n{\"decision\":1}")
        .unwrap();
    let list = cas.put_bytes(b"# bundled\nweb/\n").unwrap();
    let mut full_b = bundle(1, "b");
    full_b.facts = [fact].into();
    full_b.decisions = [dec].into();
    full_b.invariants = [Invariant::ProtectedPathsUntouched { list }].into();
    let mut h = stored(&cas, 701, "pack");
    h.contract.context.bundle = cas.put(&full_b).unwrap();
    h.digest = h.contract.digest().unwrap();

    let pack = ContextPack::contracted(701, &h, &cas, None).unwrap();
    assert!(pack.contracted_pack() && !pack.records().contains_key(&full_b.goal));
    let entries = pack.entries();
    let mf: serde_json::Value = serde_json::from_slice(&entries[MANIFEST]).unwrap();
    assert_eq!(
        (&mf["version"], mf["digests"].as_object().unwrap().len()),
        (&serde_json::json!(PACK_VERSION), entries.len() - 1)
    );
    for d in [fact, dec, list] {
        assert_eq!(entries[&record_entry(&d)], cas.get(&d).unwrap().unwrap());
    }
    assert!(ContextPack::contracted(702, &h, &cas, None).is_err());

    let absent = Sha256::of(b"never stored");
    for case in 0..3 {
        let mut lb = full_b.clone();
        match case {
            0 => {
                lb.facts.insert(absent);
            }
            1 => {
                lb.decisions.insert(absent);
            }
            _ => {
                lb.invariants
                    .insert(Invariant::ProtectedPathsUntouched { list: absent });
            }
        }
        let mut lh = h.clone();
        lh.contract.context.bundle = cas.put(&lb).unwrap();
        lh.digest = lh.contract.digest().unwrap();
        assert!(
            ContextPack::contracted(701, &lh, &cas, None)
                .unwrap_err()
                .contains("does not hold")
        );
    }
    let mut cor = h.clone();
    cor.contract.context.bundle = cas
        .put_bytes(b"spawn-context-v1\n{\"not\":\"a bundle\"}")
        .unwrap();
    cor.digest = cor.contract.digest().unwrap();
    assert!(
        ContextPack::contracted(701, &cor, &cas, None)
            .unwrap_err()
            .contains("is no bundle")
    );
}

#[test]
fn context_pack_ustar_and_tar_compat_contract() {
    let s = Scratch::new("ctx-ustar");
    let cas = cas_store(&s);
    let h = stored(&cas, 701, "ustar");
    let pack = ContextPack::contracted(701, &h, &cas, None).unwrap();

    // 2. Deterministic ustar archive, tar compatibility, member name validation
    let mem = ResidentMemory::fold(
        "agent_resident_r",
        "session_r",
        &[packet(11), packet(12)],
        MEMORY_TOKENS,
    )
    .unwrap()
    .unwrap();
    let with_mem = pack.clone().with_memory(Some(mem.clone()));
    let arch = with_mem.archive().unwrap();
    assert_eq!(arch, with_mem.clone().archive().unwrap());
    assert!(
        arch.len().is_multiple_of(512)
            && unpack(&arch).unwrap() == with_mem.entries()
            && with_mem.entries()[MEMORY] == mem.bytes
    );
    assert!(
        !ContextPack::default()
            .with_memory(Some(mem))
            .contracted_pack()
    );

    let tar_f = s.0.join("pack.tar");
    let tar_out = s.0.join("tar_out");
    std::fs::write(&tar_f, &arch).unwrap();
    std::fs::create_dir_all(&tar_out).unwrap();
    assert!(
        std::process::Command::new("tar")
            .arg("-xf")
            .arg(&tar_f)
            .arg("-C")
            .arg(&tar_out)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        std::fs::read(tar_out.join(CONTRACT)).unwrap(),
        with_mem.entries()[CONTRACT]
    );

    let long101 = "a".repeat(101);
    for bad in [
        "",
        "/etc/passwd",
        "../x",
        "a/../b",
        "a/./b",
        "a//b",
        "a/",
        "a\\b",
        "a b",
        "é.json",
        long101.as_str(),
    ] {
        assert!(ustar(&BTreeMap::from([(bad.into(), b"x".to_vec())])).is_err());
    }
    ustar(&BTreeMap::from([(
        format!("records/{}.json", "a".repeat(87)),
        b"x".to_vec(),
    )]))
    .unwrap();
}

#[test]
fn context_pack_memory_feature_slice_and_bounds_contract() {
    let s = Scratch::new("ctx-pack-b");
    let cas = cas_store(&s);
    let h = stored(&cas, 701, "pack-b");
    let pack = ContextPack::contracted(701, &h, &cas, None).unwrap();

    let fold = |sealed: &[_], budget| ResidentMemory::fold("agent_r", "session_r", sealed, budget);
    assert_eq!(fold(&[], MEMORY_TOKENS).unwrap(), None);
    let sealed = [packet(12), packet(11)];
    let full = fold(&sealed, MEMORY_TOKENS).unwrap().unwrap();
    let delta = ResidentMemory::decode(&full.bytes).unwrap();
    assert_eq!(delta.task, 12);
    assert_eq!(delta.thread_ref.session_id, "session_r");
    assert_eq!(delta.thread_ref.cursor, 0);
    assert_eq!(delta.blockers, sealed[0].1.open);
    assert_eq!(delta.changed_files.len(), sealed[0].1.touched.len());
    assert_eq!(fold(&sealed, full.bytes.len()).unwrap(), Some(full.clone()));
    let cut = fold(&sealed, full.bytes.len() - 1).unwrap().unwrap();
    let clipped = ResidentMemory::decode(&cut.bytes).unwrap();
    assert!(clipped.truncated && cut.bytes.len() < full.bytes.len());
    assert_eq!(clipped.changed_files.len() + 1, delta.changed_files.len());
    assert_eq!(clipped.thread_ref, delta.thread_ref);
    assert!(fold(&sealed, 1).is_err());
    assert!(fold(&[(Sha256::of(b"forged"), packet(99).1)], MEMORY_TOKENS).is_err());
    let (_, mut heavy) = packet(1);
    heavy.summary = Text::new("测\"\n".repeat(300)).unwrap();
    heavy.touched = (0..1300)
        .map(|i| RepoPath::new(format!("crates/path/file_{i}.rs")).unwrap())
        .collect();
    let cut = fold(&[(heavy.digest().unwrap(), heavy)], 512)
        .unwrap()
        .unwrap();
    assert!(cut.bytes.len() <= 512);
    let clipped = ResidentMemory::decode(&cut.bytes).unwrap();
    assert!(clipped.truncated && !clipped.summary.is_empty() && clipped.changed_files.is_empty());
    assert_eq!(clipped.thread_ref, delta.thread_ref);

    // 4. Feature-map slice filtering + exact byte caps + optional slice drop when tight
    let reg = serde_json::json!({
        "schema_version": 1,
        "features": [
            {"id": "z-deliver", "title": "D", "kind": "capability", "summary": "s", "files": ["crates/spawn-cli/src/deliver/mod.rs"], "relations": []},
            {"id": "a-gate", "title": "G", "kind": "capability", "summary": "g", "files": ["crates/spawn-gate/src/lib.rs"]},
            {"id": "m-web", "title": "W", "kind": "domain", "summary": "w", "files": ["web/app.ts"]},
        ]
    }).to_string();
    let dir_lease = |p: &str| {
        BTreeSet::from([FileLockLease {
            path: LeasePath::Dir(RepoPath::new(p).unwrap()),
            mode: LeaseMode::Exclusive,
        }])
    };
    let sl = feature_slice(reg.as_bytes(), &dir_lease("crates")).unwrap();
    let sp: serde_json::Value = serde_json::from_slice(&sl.bytes).unwrap();
    assert_eq!(
        sp["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a-gate", "z-deliver"]
    );
    assert!(
        feature_slice(reg.as_bytes(), &dir_lease("docs")).is_none()
            && feature_slice(b"bad", &dir_lease("crates")).is_none()
    );

    let bare_arch = pack.archive().unwrap();
    assert_eq!(pack.within(bare_arch.len()), Ok(bare_arch.len()));
    assert!(
        pack.archive_within(bare_arch.len() - 1)
            .unwrap_err()
            .contains("over the")
    );
    assert!(
        ContextPack::contracted_within(701, &h, &cas, None, 1024)
            .unwrap_err()
            .contains("over the")
    );
    assert!(
        cas.get_bounded(&h.contract.context.bundle, 8)
            .unwrap_err()
            .contains("over the")
    );
    let hint = Record::of(
        serde_json::json!({"version": PACK_VERSION, "features": []})
            .to_string()
            .into_bytes(),
    );
    let (with_h, fits) = pack
        .clone()
        .with_feature_slice_if_fits(Some(hint.clone()), pack_cap());
    assert!(fits && with_h.entries()[FEATURE_SLICE] == hint.bytes);
    let (without_h, fits_tight) = pack.with_feature_slice_if_fits(Some(hint), bare_arch.len());
    assert!(!fits_tight && !without_h.entries().contains_key(FEATURE_SLICE));
}

#[test]
fn bounded_stub_bundle_delta_and_revival_binding_contract() {
    let bounded =
        |t: &str| t.len() <= STUB_CAP && t.contains(CREDENTIALS_LINE) && t.contains(PROCESSES_LINE);

    // Max-size IDs & multibyte UTF-8 goal cut safely within STUB_CAP; inline schema & lines
    let mut big = held(i64::MAX, Some(Sha256::of(b"other")));
    big.contract.mission = i64::MIN;
    big.contract.context.through_event = i64::MIN;
    big.revision = u32::MAX;
    big.contract.goal = Text::new("€".repeat(1365)).unwrap();
    let cut = stub("New task.", i64::MAX, i64::MIN, &big, &[]);
    assert!(
        bounded(&cut)
            && cut.contains("Goal (cut; the contract has it whole): €")
            && cut.contains('…')
    );

    let h = held(612, None);
    let base_stub = stub("New task.", 612, 7, &h, &[]);
    assert!(bounded(&base_stub));
    for needle in [
        "Task #612 (mission #7) has a contract, revision 1",
        &h.digest.to_string(),
        CONTRACT_FILE,
        HANDOFF,
        "\"outcome\":{\"type\":\"done\"}",
        "\"type\":\"blob\"",
        "\"type\":\"test\"",
        "\"type\":\"check\"",
    ] {
        assert!(base_stub.contains(needle), "{needle}");
    }
    let b = h.contract.context.bundle;
    assert!(
        stub("", 612, 7, &held(612, Some(b)), &[])
            .contains(&format!("{b}, unchanged since you held it"))
    );
    let prior = Sha256::of(b"prior");
    assert!(
        stub("", 612, 7, &held(612, Some(prior)), &[]).contains(&format!("{b}, new since {prior}"))
    );
    assert!(record_file(&b).starts_with(".spawn/context/") && !record_file(&b).contains("sha256:"));

    // Contracted vs plain prompts, oversized charter/review/merge-note clamping, idempotent revival header
    let mut ov = task(612, TaskState::Revise, "resident");
    ov.charter = Some("Own spawn-core. ".repeat(250));
    ov.review_note = Some("Tests fail on Linux: ".repeat(250));
    ov.contract = Some(h.clone());
    for text in [task_prompt(&ov), resume_prompt(&ov), typed(&ov)] {
        assert!(
            bounded(&text)
                && text.contains("was sent back by the supervisor")
                && claimed_binding(&text).is_some()
        );
    }
    let plain = task(9, TaskState::Assigned, "ephemeral");
    assert!(
        task_prompt(&plain).contains("brief 9") && !task_prompt(&plain).contains(CONTRACT_FILE)
    );

    let note = "Main was merged into your workspace: ".to_string() + &"src/a.rs, ".repeat(300);
    let mut act_in = CommandAction::Input {
        text: format!("{}\n\n{note}", typed(&ov)),
        tags: vec![],
    };
    prepare(
        None,
        &work(vec![ov.clone()]),
        Some(612),
        &mut act_in,
        typed(&ov).len(),
        &Mount::Unknown,
        || Err("no".into()),
    )
    .unwrap();
    assert!(
        matches!(&act_in, CommandAction::Input { text, .. } if bounded(text) && text.contains("Main was merged"))
    );

    let mut act_res = CommandAction::Resume {
        prompt: None,
        model: None,
    };
    prepare(
        None,
        &work(vec![ov.clone()]),
        Some(612),
        &mut act_res,
        0,
        &Mount::Unknown,
        || Err("no".into()),
    )
    .unwrap();
    assert!(matches!(&act_res, CommandAction::Resume { prompt: Some(p), .. } if bounded(p)));
}

#[test]
fn revival_header_idempotency_and_clamping_contract() {
    let h = held(612, None);
    let mut ov = task(612, TaskState::Revise, "resident");
    ov.charter = Some("Own spawn-core. ".repeat(250));
    ov.review_note = Some("Tests fail on Linux: ".repeat(250));
    ov.contract = Some(h.clone());
    let hdr = revival_header(612, &h);
    let st_text = task_prompt_with(&ov, &[&format!("\n\nlost ({})", "exit 137, ".repeat(100))]);
    assert!(st_text.len() <= STUB_CAP);
    let mut rev_st = start_action(&st_text);
    for _ in 0..3 {
        rev_st = opened(rev_st, &hdr);
    }
    assert!(
        matches!(&rev_st, CommandAction::Start { prompt, .. } if prompt == &st_text && prompt.matches(") has a contract, revision ").count() == 1)
    );
    let rev_res = opened(
        CommandAction::Resume {
            prompt: Some("restarted".into()),
            model: None,
        },
        &hdr,
    );
    assert_eq!(opened(rev_res.clone(), &hdr), rev_res);
    assert!(
        matches!(&rev_res, CommandAction::Resume { prompt: Some(p), .. } if p.len() <= STUB_CAP && claimed_binding(p) == Some(binding(612, h.contract.mission, &h).as_str()))
    );
}

#[test]
fn l1_tmpfs_mount_context_delivery_and_d6_handoff_seal_contract() {
    // 1. Mount lookup priority (root > L1 > absent), L1 prepare/mark/write_held, absent input held
    let s = Scratch::new("l1-mounts");
    let cas = cas_store(&s);
    let (root, l1) = (s.0.join("ws"), s.0.join("tmpfs"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&l1).unwrap();
    let mounts = Mounts::new(root.clone(), Some(l1.clone()));
    assert_eq!(
        (
            mounts.mount("agent_resident_core"),
            mounts.dir("agent_resident_core")
        ),
        (Mount::Absent, None)
    );

    let whole = stored(&cas, 7, "seven");
    let tasks = work(vec![contracted(7, TaskState::Assigned, whole.clone())]);
    let mut order = Order {
        agent_id: "agent_resident_core".into(),
        session_id: "session_resident_core".into(),
        key: "deliver-7-0".into(),
        action: CommandAction::Input {
            text: "typed".into(),
            tags: vec![],
        },
        task: Some(7),
    };
    assert!(
        prepare(
            None,
            &tasks,
            order.task,
            &mut order.action,
            0,
            &mounts.mount(&order.agent_id),
            || Ok(cas_store(&s))
        )
        .unwrap_err()
        .contains("mounted nowhere")
    );

    let in_l1 = l1.join("agent_resident_core");
    std::fs::create_dir_all(&in_l1).unwrap();
    assert_eq!(
        (
            mounts.mount("agent_resident_core"),
            bare(&root).mount("agent_resident_core")
        ),
        (Mount::At(in_l1.clone()), Mount::Absent)
    );
    prepare(
        None,
        &tasks,
        order.task,
        &mut order.action,
        0,
        &mounts.mount(&order.agent_id),
        || Ok(cas_store(&s)),
    )
    .unwrap();
    assert_eq!(contract_in(&in_l1), whole.digest);
    assert!(
        !root
            .join("agent_resident_core")
            .join(CONTRACT_FILE)
            .exists()
    );
    mark_delivery(&mounts, &order).unwrap();
    assert!(in_l1.join(delivery_mark("deliver-7-0").as_path()).is_file());
    assert!(
        write_held(
            None,
            &work(vec![contracted(7, TaskState::Delivered, whole.clone())]),
            &mounts,
            Ok(&cas)
        )
        .is_empty()
    );

    let under_root = root.join("agent_resident_core");
    std::fs::create_dir_all(&under_root).unwrap();
    assert_eq!(mounts.dir("agent_resident_core"), Some(under_root));
}

fn publish_l1_snap(
    d6_cas: &CasMerkleStore,
    ledger: &PostgresRefLedger,
    kind: D6RefKind,
    ref_name: &str,
    text: &str,
    parents: &[Digest],
) -> PublishedSnapshot {
    let (b, sz) = d6_cas.put_bytes_blob(text.as_bytes()).unwrap();
    let tr = d6_cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry {
                kind: TreeEntryKind::File,
                name: b"a.rs".to_vec(),
                id: b.as_bytes(),
                size: sz,
            }])
            .unwrap(),
        )
        .unwrap();
    let body = spawn_host::format_commit_body(
        "Spawn Test <test@spawn.local> 1700000000 +0000",
        "Spawn Test <test@spawn.local> 1700000000 +0000",
        &format!("{ref_name}\n"),
    );
    d6_cas
        .publish_snapshot(
            ledger,
            &PublishRequest {
                project: "l1",
                ref_name,
                kind,
                expected_ref: None,
                tree: &tr,
                parents,
                commit_body: &body,
                created_at_ms: 1_700_000_000_000,
                reason: ref_name,
                landing_task_id: None,
            },
        )
        .unwrap()
}

#[test]
fn l1_d6_handoff_seal_and_contract_lock_e2e() {
    // 2. End-to-end PG + D6 CAS L1 handoff sealing & gated contract immutability
    let db = Db::new("l1_sealed");
    let (mut t, mut f, droot) = delivered_task(&db, "l1sealed");
    db.client()
        .execute(
            "select spawn_mission_configure($1, $2, 'gate', null, null)",
            &[&t.mission_id, &"/tmp/gate.sh"],
        )
        .unwrap();
    let cas_dir = crate::config::D6RuntimeConfig::from_env()
        .unwrap()
        .effective_cas_dir(&droot);
    let d6_cas = CasMerkleStore::open(&cas_dir).unwrap();
    let ledger = PostgresRefLedger::new(std::sync::Arc::clone(&db.store));

    let base = publish_l1_snap(&d6_cas, &ledger, D6RefKind::Main, "main", "one\n", &[]);
    let turn = publish_l1_snap(
        &d6_cas,
        &ledger,
        D6RefKind::Branch,
        &t.agent_id,
        "two\n",
        &[base.snapshot],
    );

    let src: String = db
        .client()
        .query_one(
            "select sources ->> 0 from mission_missions where id = $1",
            &[&t.mission_id],
        )
        .unwrap()
        .get(0);
    let mut c = held(t.id, None).contract;
    c.mission = t.mission_id;
    c.source = Text::new(src).unwrap();
    c.base.commit = CommitId::new(base.git_oid.to_string()).unwrap();
    c.leases = [FileLockLease {
        path: LeasePath::File(RepoPath::new("a.rs").unwrap()),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    c.invariants.retain(|i| {
        !matches!(
            i,
            Invariant::ProtectedPathsUntouched { .. } | Invariant::RegistryCoversFiles {}
        )
    });
    db.store.task_contract(&c).unwrap();
    let hc = db.store.task_contract_held(t.id).unwrap().unwrap();

    db.store
        .append(NewEvent {
            agent_id: AgentId::new(t.agent_id.clone()).unwrap(),
            session_id: SessionId::new(t.session_id.clone()).unwrap(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("commit:{}", turn.git_oid)),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::TurnStopped,
                artifact: ArtifactRef {
                    project: "l1".into(),
                    branch: BranchName::new(t.agent_id.clone()).unwrap(),
                    commit: CommitId::new(turn.git_oid.to_string()).unwrap(),
                },
                files: vec![],
            },
        })
        .unwrap();
    f.checkpoint = Some(turn.git_oid.to_string());
    t.contract = Some(hc.clone());

    let dl1 = droot.join("tmpfs");
    std::fs::create_dir_all(&dl1).unwrap();
    let dws = dl1.join(&t.agent_id);
    std::fs::rename(droot.join(&t.agent_id), &dws).unwrap();

    verify_l1_handoff_seal_and_contract_lock(&db, &t, &f, &droot, &dl1, hc);
    let _ = std::fs::remove_dir_all(&droot);
}

fn verify_l1_handoff_seal_and_contract_lock(
    db: &Db,
    t: &super::super::rows::TaskRow,
    f: &crate::dispatch::Facts,
    droot: &std::path::Path,
    dl1: &std::path::Path,
    hc: spawn_postgres::HeldContract,
) {
    let dws = dl1.join(&t.agent_id);
    // Prose report in L1 refused for contracted task; bare root sees nothing; valid handoff seals & locks contract
    std::fs::write(dws.join(REPORT), "## Outcome\ndone\n").unwrap();
    assert!(collect_mounted(db, t, f, &bare(droot)).is_empty());
    assert!(
        collect_mounted(
            db,
            t,
            f,
            &Mounts::new(droot.to_path_buf(), Some(dl1.to_path_buf()))
        )[0]
        .contains("handoff not taken")
    );

    std::fs::write(dws.join(HANDOFF), format!("{{\"contract\":\"{}\",\"outcome\":{{\"type\":\"done\"}},\"summary\":\"a.rs says two\",\"facts\":[],\"artifacts\":[],\"open\":[]}}", hc.digest)).unwrap();
    let sealed_lines = collect_mounted(
        db,
        t,
        f,
        &Mounts::new(droot.to_path_buf(), Some(dl1.to_path_buf())),
    );
    assert!(
        sealed_lines
            .iter()
            .any(|l| l.contains(&format!("task #{} reported, handoff", t.id)))
    );
    assert_eq!(db.task(t.id).0, "reported");
    let row = db
        .store
        .gated_missions()
        .unwrap()
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| m["tasks"].as_array().cloned().unwrap_or_default())
        .find(|r| r["id"] == t.id)
        .unwrap();
    assert_eq!(
        (&row["state"], &row["unsealed"]),
        (&serde_json::json!("reported"), &serde_json::json!(false))
    );

    let mut next_c = hc.contract;
    next_c.revision += 1;
    next_c.goal = Text::new("Another goal").unwrap();
    assert!(
        db.store
            .task_contract(&next_c)
            .unwrap_err()
            .to_string()
            .contains("send it back first")
    );
}

#[test]
fn exact_repeated_projections_and_component_budgets_are_reported() {
    let s = Scratch::new("projection-stats");
    let cas = cas_store(&s);
    let h = stored(&cas, 901, "projection-stats");
    let pack = ContextPack::contracted(901, &h, &cas, None).unwrap();
    let stats = pack.projection_stats();
    assert!(stats.exact_repeated_projections >= 1);
    assert!(stats.components[CONTRACT].bytes > 0);
    assert_eq!(
        stats.components[CONTRACT].tokens,
        stats.components[CONTRACT].bytes
    );
    assert!(stats.components["records"].projections >= 1);
    let entries = pack.entries();
    let manifest: serde_json::Value = serde_json::from_slice(&entries[MANIFEST]).unwrap();
    assert_eq!(
        manifest["projections"]["exact_repeated_projections"],
        serde_json::json!(stats.exact_repeated_projections)
    );
    let with_brief = crate::deliver::pack_archive_with_brief(&pack, "do the task").unwrap();
    let brief_entries = unpack(&with_brief).unwrap();
    let brief_manifest: serde_json::Value =
        serde_json::from_slice(&brief_entries[MANIFEST]).unwrap();
    assert_eq!(
        brief_manifest["projections"]["exact_repeated_projections"],
        serde_json::json!(stats.exact_repeated_projections)
    );
}

#[test]
fn scoped_memory_is_path_bound_read_only_global_and_absent_from_proofs() {
    use spawn_core::coord::{
        BaseRef, ChainAttestation, ProofInputs, ResultMerge, compute_proof_digest,
    };

    use super::super::scoped_memory::{MemoryScope, Owner, SCOPED_MEMORY, ScopedMemory};

    let s = Scratch::new("scoped-memory");
    let root = s.0.join("server-memory");
    assert!(MemoryScope::new(Owner::Task, 0).is_err());
    assert!(ScopedMemory::load(&root, 0, None).is_err());

    let (handoff_digest, handoff) = packet(901);
    let handoff_bytes = handoff.encode().unwrap();
    let result = BaseRef {
        commit: handoff.commit.clone(),
        snapshot: Sha256::of(b"snapshot"),
    };
    let producer = Text::new("agent_worker_901").unwrap();
    let attestation = ChainAttestation::Unverified {};
    let result_merge = ResultMerge::Direct {};
    let proof_inputs = || ProofInputs {
        contract: &handoff_digest,
        handoff: &handoff_digest,
        result: &result,
        result_merge: &result_merge,
        producer: &producer,
        producer_model: None,
        attestation: &attestation,
        merkle_changes: &[],
        sources: &[],
    };
    let proof_before = compute_proof_digest(&proof_inputs()).unwrap();
    let folded_before = ResidentMemory::fold(
        "agent_worker_901",
        "session_worker_901",
        &[(handoff_digest, handoff.clone())],
        MEMORY_TOKENS,
    )
    .unwrap();

    std::fs::create_dir_all(root.join("task/901")).unwrap();
    std::fs::write(
        root.join("task/901/pitfalls.md"),
        "never repeat this task-specific mistake",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("mission/9")).unwrap();
    std::fs::write(
        root.join("mission/9/constraints.md"),
        "mission-local constraint",
    )
    .unwrap();
    assert!(!root.join("global").exists());

    let loaded = ScopedMemory::load(&root, 901, Some(9)).unwrap();
    let record = loaded.record().unwrap().unwrap();
    let view: serde_json::Value = serde_json::from_slice(&record.bytes).unwrap();
    assert_eq!(
        view["task"]["pitfalls"],
        "never repeat this task-specific mistake"
    );
    assert_eq!(view["mission"]["constraints"], "mission-local constraint");
    assert_eq!(
        view["promotion_candidates"][0]["global_rule"],
        serde_json::Value::Null
    );
    assert!(
        view["global_experience"]
            .as_str()
            .unwrap()
            .contains("read-only")
    );
    let pack = ContextPack::default().with_scoped_memory(Some(record));
    assert!(pack.entries().contains_key(SCOPED_MEMORY));

    let folded_after = ResidentMemory::fold(
        "agent_worker_901",
        "session_worker_901",
        &[(handoff_digest, handoff.clone())],
        MEMORY_TOKENS,
    )
    .unwrap();
    assert_eq!(folded_before, folded_after);
    assert_eq!(handoff.encode().unwrap(), handoff_bytes);
    assert_eq!(handoff.digest().unwrap(), handoff_digest);
    assert_eq!(compute_proof_digest(&proof_inputs()).unwrap(), proof_before);
}

#[test]
fn scoped_memory_note_reads_reject_symlink_fifo_and_oversized_files() {
    use super::super::scoped_memory::ScopedMemory;

    let s = Scratch::new("scoped-memory-files");
    let root = s.0.join("memory");
    let note = root.join("task/902/pitfalls.md");
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    let secret = s.0.join("secret.txt");
    std::fs::write(&secret, "owner only").unwrap();
    std::os::unix::fs::symlink(&secret, &note).unwrap();
    assert!(ScopedMemory::load(&root, 902, None).is_err());
    std::fs::remove_file(&note).unwrap();

    assert!(
        std::process::Command::new("mkfifo")
            .arg(&note)
            .status()
            .unwrap()
            .success()
    );
    let started = std::time::Instant::now();
    assert!(ScopedMemory::load(&root, 902, None).is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    std::fs::remove_file(&note).unwrap();

    std::fs::write(&note, vec![b'x'; spawn_core::coord::RECORD_CAP + 1]).unwrap();
    assert!(ScopedMemory::load(&root, 902, None).is_err());
    std::fs::write(&note, "small note").unwrap();
    assert!(ScopedMemory::load(&root, 902, None).is_ok());
}

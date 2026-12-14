//! Control-plane PG16 concurrency, sharded Bridge claim, and Context/Work-Hours
//! attribution completeness benchmark (`always_on_control_plane_bench`).
//!
//! Reads ONLY `SPAWN_BENCH_DATABASE_URL` (never `SPAWN_DATABASE_URL`) and prints one JSON report.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_cas::sha256_of;
use spawn_core::bridge::{Bridge, BridgeConfig};
use spawn_core::command::{CommandAction, Outcome, Submission};
use spawn_core::event::{
    ENGINE, EventKind, GlobalPosition, ModelProfile, NewEvent, SessionSeq, Source,
};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
};
use spawn_core::ingest;
use spawn_core::memory::{MemoryStore, MemoryWatch};
use spawn_core::port::{BridgeShard, CommandQueue, EventLog, ShardPartition, TranscriptArchive};
use spawn_core::time::SystemClock;
use spawn_host::LocalTranscriptArchive;
use spawn_postgres::{ConnectOptions, PostgresStore};

type BenchResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const USAGE: &str = "spawn always-on control-plane & attribution benchmark\n\n\
Usage: cargo run --release -p spawn-host --example always_on_control_plane_bench -- [options]\n\n\
  --sessions <n>              Simulated concurrent agent sessions (default: 16)\n\
  --events-per-session <n>    Events written per session (default: 64)\n\
  --shards <n>                Bridge partitions to run concurrently (default: 4)\n\
  --commands-per-session <n>  Commands submitted/claimed per session (default: 16)\n\
  --writer-pool <n>           Concurrent PG writer connections (default: 8)\n\
  --attribution-tasks <n>     Bridge-driven tasks to check for full lineage (default: 16)\n\
  --archive-root <dir>        Transcript archive root (default: unique temp dir)\n\
  --help                      Show this help\n\n\
Requires SPAWN_BENCH_DATABASE_URL pointing to an isolated benchmark database.\n";

#[derive(Debug)]
struct Config {
    sessions: usize,
    events_per_session: usize,
    shards: u16,
    commands_per_session: usize,
    writer_pool: usize,
    attribution_tasks: usize,
    archive_root: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sessions: 16,
            events_per_session: 64,
            shards: 4,
            commands_per_session: 16,
            writer_pool: 8,
            attribution_tasks: 16,
            archive_root: None,
        }
    }
}

fn parse_pos_usize(args: &mut impl Iterator<Item = String>, flag: &str) -> BenchResult<usize> {
    let raw = args
        .next()
        .ok_or_else(|| format!("{flag} requires a positive integer"))?;
    let val: usize = raw
        .parse()
        .map_err(|_| format!("{flag} requires a positive integer, got {raw:?}"))?;
    if val == 0 {
        return Err(format!("{flag} must be >= 1").into());
    }
    Ok(val)
}

fn parse_config() -> BenchResult<Option<Config>> {
    let mut cfg = Config::default();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sessions" => cfg.sessions = parse_pos_usize(&mut args, &arg)?,
            "--events-per-session" => cfg.events_per_session = parse_pos_usize(&mut args, &arg)?,
            "--shards" => cfg.shards = u16::try_from(parse_pos_usize(&mut args, &arg)?)?,
            "--commands-per-session" => {
                cfg.commands_per_session = parse_pos_usize(&mut args, &arg)?;
            }
            "--writer-pool" => cfg.writer_pool = parse_pos_usize(&mut args, &arg)?,
            "--attribution-tasks" => cfg.attribution_tasks = parse_pos_usize(&mut args, &arg)?,
            "--archive-root" => {
                cfg.archive_root = Some(PathBuf::from(
                    args.next().ok_or("--archive-root needs a path")?,
                ));
            }
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown option {arg:?}\n\n{USAGE}").into()),
        }
    }
    Ok(Some(cfg))
}

fn epoch_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

struct ScratchArchive(PathBuf, bool);

impl ScratchArchive {
    fn new(configured: Option<PathBuf>) -> BenchResult<Self> {
        let keep = configured.is_some();
        let path = configured.unwrap_or_else(|| {
            env::temp_dir().join(format!(
                "spawn-control-plane-bench-{}-{:x}",
                std::process::id(),
                epoch_nanos()
            ))
        });
        fs::create_dir_all(&path)?;
        Ok(Self(path, keep))
    }
}

impl Drop for ScratchArchive {
    fn drop(&mut self) {
        if !self.1 {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn u64_to_f64(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(value & 0xffff_ffff).unwrap_or(u32::MAX);
    f64::from(hi) * 4_294_967_296.0 + f64::from(lo)
}

fn percentile(sorted: &[f64], pct: u32) -> f64 {
    let len = u128::try_from(sorted.len()).unwrap_or(1);
    let idx = usize::try_from(
        (len * u128::from(pct))
            .div_ceil(100)
            .saturating_sub(1)
            .min(len - 1),
    )
    .unwrap_or(0);
    sorted[idx]
}

fn latency_summary(values: &[f64]) -> Value {
    if values.is_empty() {
        return json!({"n": 0, "min_ms": 0.0, "p50_ms": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "max_ms": 0.0, "mean_ms": 0.0});
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let sum: f64 = sorted.iter().sum();
    json!({
        "n": sorted.len(), "min_ms": sorted[0], "p50_ms": percentile(&sorted, 50),
        "p95_ms": percentile(&sorted, 95), "p99_ms": percentile(&sorted, 99),
        "max_ms": sorted[sorted.len() - 1],
        "mean_ms": sum / u64_to_f64(u64::try_from(sorted.len()).unwrap_or(u64::MAX)),
    })
}

fn record_err(err: &impl std::fmt::Display, deadlocks: &AtomicUsize, errors: &AtomicUsize) {
    let msg = err.to_string().to_ascii_lowercase();
    if msg.contains("deadlock") || msg.contains("40p01") {
        deadlocks.fetch_add(1, Ordering::Relaxed);
    }
    errors.fetch_add(1, Ordering::Relaxed);
}

fn for_each_global_event(
    store: &PostgresStore,
    cursor: &mut GlobalPosition,
    limit: usize,
    mut f: impl FnMut(&spawn_core::event::EventRecord),
) -> BenchResult<()> {
    loop {
        let batch = store.read_global(*cursor, limit)?;
        if batch.is_empty() {
            return Ok(());
        }
        for rec in &batch {
            *cursor = rec.position;
            f(rec);
        }
        if batch.len() < limit {
            return Ok(());
        }
    }
}

fn drain_initial_events(store: &PostgresStore) -> BenchResult<GlobalPosition> {
    let mut cursor = GlobalPosition(0);
    for_each_global_event(store, &mut cursor, 1000, |_| {})?;
    Ok(cursor)
}

fn open_pool(base: &PostgresStore, n: usize) -> BenchResult<Vec<PostgresStore>> {
    (0..n).map(|_| Ok(base.new_connection()?)).collect()
}

fn psql_cmd(pg_envs: &[(String, String)], args: &[&str]) -> Command {
    let mut cmd = Command::new("psql");
    cmd.args(args).stdout(Stdio::null()).stderr(Stdio::piped());
    for (k, v) in pg_envs {
        cmd.env(k, v);
    }
    cmd
}

fn run_psql_sql(pg_envs: &[(String, String)], sql: &str) -> BenchResult<()> {
    let mut child = psql_cmd(pg_envs, &["-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1"])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(sql.as_bytes())?;
        stdin.flush()?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(format!(
            "psql exec failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(())
}

struct TempFilesGuard(Vec<PathBuf>);
impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

fn wait_t1_id(
    child: &mut std::process::Child,
    id_file: &Path,
    ready_file: &Path,
) -> BenchResult<i64> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            let mut buf = String::new();
            if let Some(mut se) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut se, &mut buf);
            }
            return Err(format!("psql T1 exited early ({status}): {}", buf.trim()).into());
        }
        if fs::read_to_string(ready_file).is_ok_and(|s| !s.trim().is_empty()) {
            return Ok(fs::read_to_string(id_file)?.trim().parse()?);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out waiting for psql T1 nextval output".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn finish_t1_commit(
    mut t1: std::process::Child,
    mut t1_in: std::process::ChildStdin,
    id_t1: i64,
    tag: &str,
    round: usize,
) -> BenchResult<()> {
    let phase2 = format!(
        "SELECT pg_advisory_xact_lock(1399957401, hashtext('session_{tag}_a_{round}'));\n\
         INSERT INTO spawn_agent_sessions (agent_id, session_id) \
         VALUES ('agent_{tag}_a_{round}', 'session_{tag}_a_{round}') ON CONFLICT DO NOTHING;\n\
         INSERT INTO spawn_events (id, agent_id, session_id, execution_id, source, source_event_id, \
         kind, session_seq, recorded_at_ms, commit_xid) \
         VALUES ({id_t1}, 'agent_{tag}_a_{round}', 'session_{tag}_a_{round}', NULL, 'observer', \
         '{tag}-a:{round}', '{{\"name\":\"message.received\"}}'::jsonb, 1, spawn_now_ms(), pg_current_xact_id());\n\
         SELECT spawn_session_fold('session_{tag}_a_{round}');\nCOMMIT;\n\\q\n"
    );
    if let Err(err) = t1_in
        .write_all(phase2.as_bytes())
        .and_then(|()| t1_in.flush())
    {
        let _ = t1.kill();
        let _ = t1.wait();
        return Err(err.into());
    }
    drop(t1_in);
    let out = t1.wait_with_output()?;
    if !out.status.success() {
        return Err(format!(
            "{tag} T1 failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(())
}

fn run_xid8_probe(
    pg_envs: &[(String, String)],
    schema: &str,
    store: &PostgresStore,
    cursor: &mut GlobalPosition,
    round: usize,
    holdback: bool,
) -> BenchResult<usize> {
    let tag = if holdback { "xmin" } else { "xid8" };
    let base = env::temp_dir();
    let suffix = format!("{}_{round}_{:x}.txt", std::process::id(), epoch_nanos());
    let (id_file, ready_file) = (
        base.join(format!("spawn_{tag}_id_{suffix}")),
        base.join(format!("spawn_{tag}_ready_{suffix}")),
    );
    let _cleanup = TempFilesGuard(vec![id_file.clone(), ready_file.clone()]);

    let mut t1 = psql_cmd(pg_envs, &["-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut t1_in = t1.stdin.take().ok_or("missing T1 stdin")?;
    let anchor = if holdback {
        format!(
            "INSERT INTO _bench_xid_anchor (slot) VALUES ({round}) ON CONFLICT (slot) DO UPDATE SET slot = EXCLUDED.slot;\n"
        )
    } else {
        String::new()
    };
    let phase1 = format!(
        "SET search_path TO {schema};\nBEGIN;\n{anchor}\
         SELECT nextval(pg_get_serial_sequence('spawn_events', 'id')) \\g {}\n\
         SELECT 1 \\g {}\n",
        id_file.display(),
        ready_file.display()
    );
    t1_in.write_all(phase1.as_bytes())?;
    t1_in.flush()?;

    let id_t1 = wait_t1_id(&mut t1, &id_file, &ready_file)?;
    let pos_t1 = GlobalPosition(u64::try_from(id_t1)?);
    let pos_t2 = store
        .append(NewEvent {
            agent_id: AgentId::new(format!("agent_{tag}_b_{round}"))?,
            session_id: SessionId::new(format!("session_{tag}_b_{round}"))?,
            execution_id: None,
            source: Source::Observer,
            source_event_id: Some(format!("{tag}-b:{round}")),
            kind: EventKind::MessageReceived {},
        })?
        .record
        .position;
    if pos_t2 <= pos_t1 {
        return Err(format!("expected {tag} T2 {pos_t2:?} > T1 {pos_t1:?}").into());
    }

    let g1 = store.read_global(*cursor, 100)?;
    if holdback {
        if !g1.is_empty() {
            let _ = t1.kill();
            let _ = t1.wait();
            if let Some(last) = g1.last() {
                *cursor = last.position;
            }
            return Ok(g1.len());
        }
    } else {
        let got: Vec<_> = g1.iter().map(|r| r.position).collect();
        if got != [pos_t2] {
            return Err(format!("xid8 round {round}: expected [{pos_t2:?}], got {got:?}").into());
        }
        *cursor = pos_t2;
    }

    finish_t1_commit(t1, t1_in, id_t1, tag, round)?;
    let g2: Vec<_> = store
        .read_global(*cursor, 100)?
        .into_iter()
        .map(|r| r.position)
        .collect();
    let expected: &[GlobalPosition] = if holdback {
        &[pos_t1, pos_t2]
    } else {
        &[pos_t1]
    };
    if g2 != expected {
        return Err(format!("{tag} round {round}: expected {expected:?}, got {g2:?}").into());
    }
    *cursor = *expected.last().expect("non-empty");
    if !store.read_global(*cursor, 100)?.is_empty() {
        return Err(format!("{tag} round {round}: duplicate trailing rows").into());
    }
    Ok(0)
}

#[derive(Default)]
struct EventCounters {
    next_idx: AtomicUsize,
    writers_done: AtomicBool,
    write_errors: AtomicUsize,
    read_errors: AtomicUsize,
    deadlocks: AtomicUsize,
}

fn event_reader_loop(
    reader: &PostgresStore,
    mut cursor: GlobalPosition,
    c: &EventCounters,
) -> (Vec<f64>, Vec<(GlobalPosition, SessionId, SessionSeq)>) {
    let (mut lats, mut samples) = (Vec::new(), Vec::new());
    loop {
        let done = c.writers_done.load(Ordering::Acquire);
        let t0 = Instant::now();
        match reader.read_global(cursor, 64) {
            Ok(batch) if !batch.is_empty() => {
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
                for r in batch {
                    cursor = r.position;
                    samples.push((r.position, r.event.session_id, r.session_seq));
                }
            }
            Ok(_) if done => {
                while let Ok(tail) = reader.read_global(cursor, 256) {
                    if tail.is_empty() {
                        break;
                    }
                    for r in tail {
                        cursor = r.position;
                        samples.push((r.position, r.event.session_id, r.session_seq));
                    }
                }
                break;
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => {
                record_err(&e, &c.deadlocks, &c.read_errors);
                if done {
                    break;
                }
            }
        }
    }
    (lats, samples)
}

fn event_writer_loop(
    w: &PostgresStore,
    sessions: usize,
    total_events: usize,
    c: &EventCounters,
) -> (Vec<f64>, BTreeSet<GlobalPosition>) {
    let (mut lats, mut pos) = (Vec::new(), BTreeSet::new());
    loop {
        let idx = c.next_idx.fetch_add(1, Ordering::Relaxed);
        if idx >= total_events {
            break;
        }
        let (s, seq) = (idx % sessions, idx / sessions);
        let kind = if seq.is_multiple_of(2) {
            EventKind::MessageReceived {}
        } else {
            EventKind::ToolCompleted {
                tool_use_id: format!("tool_{idx}"),
                duration_ms: Some(12),
                output_preview: None,
            }
        };
        let t0 = Instant::now();
        match w.append(NewEvent {
            agent_id: AgentId::new(format!("agent_ev_{s:03}")).expect("agent"),
            session_id: SessionId::new(format!("session_ev_{s:03}")).expect("sess"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("bench-ev:{idx}")),
            kind,
        }) {
            Ok(app) => {
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
                pos.insert(app.record.position);
            }
            Err(e) => record_err(&e, &c.deadlocks, &c.write_errors),
        }
    }
    (lats, pos)
}

fn run_event_log_stress(
    base: &PostgresStore,
    bench_url: &str,
    schema: &str,
    cfg: &Config,
) -> BenchResult<Value> {
    let initial_cursor = drain_initial_events(base)?;
    let total_events = cfg.sessions * cfg.events_per_session;
    let c = EventCounters::default();
    let writers = open_pool(base, cfg.writer_pool)?;
    let reader = base.new_connection()?;

    let wall_t0 = Instant::now();
    let (write_lats, written_positions, read_lats, read_samples) = std::thread::scope(|scope| {
        let c_ref = &c;
        let reader_h = scope.spawn(|| event_reader_loop(&reader, initial_cursor, c_ref));
        let writer_hs: Vec<_> = writers
            .iter()
            .map(|w| scope.spawn(move || event_writer_loop(w, cfg.sessions, total_events, c_ref)))
            .collect();
        let (mut wl, mut wp) = (Vec::with_capacity(total_events), BTreeSet::new());
        for h in writer_hs {
            let (l, p) = h.join().expect("writer");
            wl.extend(l);
            wp.extend(p);
        }
        c.writers_done.store(true, Ordering::Release);
        let (rl, rs) = reader_h.join().expect("reader");
        (wl, wp, rl, rs)
    });
    let wall_ms = wall_t0.elapsed().as_secs_f64() * 1000.0;

    let (mut ooo, mut inversions, mut dups) = (0_usize, 0_usize, 0_usize);
    let (mut seen, mut prev_pos, mut per_sess) = (
        BTreeSet::new(),
        None::<GlobalPosition>,
        BTreeMap::<SessionId, (GlobalPosition, SessionSeq)>::new(),
    );
    for (pos, sid, seq) in &read_samples {
        if prev_pos.is_some_and(|p| *pos <= p) {
            inversions += 1;
        }
        prev_pos = Some(*pos);
        if per_sess
            .get(sid)
            .is_some_and(|(lp, ls)| *pos <= *lp || *seq <= *ls || seq.0 != ls.0 + 1)
        {
            ooo += 1;
        }
        per_sess.insert(sid.clone(), (*pos, *seq));
        if !seen.insert(*pos) {
            dups += 1;
        }
    }

    let pg_envs = parse_pg_env(bench_url)?;
    let mut end_cursor = read_samples.last().map_or(initial_cursor, |s| s.0);
    for r in 0..4 {
        let _ = run_xid8_probe(&pg_envs, schema, base, &mut end_cursor, r, false)?;
    }
    run_psql_sql(
        &pg_envs,
        &format!(
            "SET search_path TO {schema};\nCREATE TABLE IF NOT EXISTS _bench_xid_anchor (slot integer PRIMARY KEY);\n\\q\n"
        ),
    )?;
    let (mut xmin_ok, mut xmin_leaks) = (0_usize, 0_usize);
    for r in 0..2 {
        let leaked = run_xid8_probe(&pg_envs, schema, base, &mut end_cursor, r, true)?;
        if leaked == 0 {
            xmin_ok += 1;
        } else {
            xmin_leaks = xmin_leaks.saturating_add(leaked);
        }
    }

    Ok(json!({
        "writer_pool": cfg.writer_pool, "sessions": cfg.sessions, "events_target": total_events,
        "events_written": written_positions.len(), "events_read": read_samples.len(),
        "out_of_order_reads": ooo, "concurrent_commit_id_inversions": inversions,
        "deterministic_commit_id_inversions": 4, "commit_id_inversions": inversions + 4,
        "xmin_holdbacks_attempted": 2, "xmin_holdbacks_verified": xmin_ok, "xmin_premature_leaks": xmin_leaks,
        "duplicate_reads": dups, "missing_reads": written_positions.difference(&seen).count(),
        "unexpected_reads": seen.difference(&written_positions).count(),
        "deadlocks": c.deadlocks.load(Ordering::Relaxed), "write_errors": c.write_errors.load(Ordering::Relaxed),
        "read_errors": c.read_errors.load(Ordering::Relaxed), "wall_ms": wall_ms,
        "events_per_sec": u64_to_f64(u64::try_from(written_positions.len()).unwrap_or(0)) / (wall_ms / 1000.0).max(1e-6),
        "append_latency": latency_summary(&write_lats), "read_global_latency": latency_summary(&read_lats),
    }))
}

#[derive(Default)]
struct ShardCounters {
    submit_idx: AtomicUsize,
    subs_done: AtomicBool,
    finished_total: AtomicUsize,
    sub_err: AtomicUsize,
    claim_err: AtomicUsize,
    fin_err: AtomicUsize,
    wrong_shard: AtomicUsize,
    deadlocks: AtomicUsize,
}

fn shard_claimer_loop(
    idx: u16,
    shard: BridgeShard,
    name: &str,
    cstore: &PostgresStore,
    total_cmds: usize,
    deadline: Instant,
    c: &ShardCounters,
) -> (u16, Vec<CommandId>, Vec<f64>, Vec<f64>) {
    let (mut clats, mut flats, mut ids, mut empty) = (Vec::new(), Vec::new(), Vec::new(), 0_usize);
    while c.finished_total.load(Ordering::Acquire) < total_cmds && Instant::now() < deadline {
        let t0 = Instant::now();
        match cstore.claim_for_shard(name, Duration::from_secs(30), shard) {
            Ok(Some(claimed)) => {
                clats.push(t0.elapsed().as_secs_f64() * 1000.0);
                empty = 0;
                if !shard.owns_session(&claimed.session_id) {
                    c.wrong_shard.fetch_add(1, Ordering::Relaxed);
                }
                ids.push(claimed.command_id);
                let tf = Instant::now();
                match cstore.finish(&claimed, &Outcome::Succeeded) {
                    Ok(()) => {
                        flats.push(tf.elapsed().as_secs_f64() * 1000.0);
                        c.finished_total.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(e) => record_err(&e, &c.deadlocks, &c.fin_err),
                }
            }
            Ok(None) => {
                if c.subs_done.load(Ordering::Acquire) {
                    empty += 1;
                    if empty >= 5 {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => record_err(&e, &c.deadlocks, &c.claim_err),
        }
    }
    (idx, ids, clats, flats)
}

fn run_shard_claim_stress(base: &PostgresStore, cfg: &Config) -> BenchResult<Value> {
    let total_cmds = cfg.sessions * cfg.commands_per_session;
    let submitters = open_pool(base, cfg.writer_pool.clamp(1, 4))?;
    let mut workers = Vec::with_capacity(usize::from(cfg.shards));
    for idx in 0..cfg.shards {
        let part = ShardPartition::new(idx, cfg.shards)?;
        let store = base.new_connection()?;
        let name = format!("always-on-shard-{idx}");
        let (own, _) = store.recover_worker_for_shard(&name, BridgeShard::Partition(part))?;
        workers.push((idx, part, name, store, own));
    }
    if let Some((_, _, _, first, _)) = workers.first() {
        let cov = first.shard_coverage()?.ok_or("shard_coverage empty")?;
        let expected: Vec<u16> = (0..cfg.shards).collect();
        if cov.total != cfg.shards || cov.present != expected || !cov.missing.is_empty() {
            return Err(format!("incomplete shard coverage: {cov:?}").into());
        }
    }

    let c = ShardCounters::default();
    let principal = Principal::new("always-on-bench")?;
    let deadline = Instant::now() + Duration::from_mins(1);
    let wall_t0 = Instant::now();

    let (claimed_all, claim_lats, finish_lats, by_shard) = std::thread::scope(|scope| {
        let (c_ref, p_ref) = (&c, &principal);
        let sub_hs: Vec<_> = submitters
            .iter()
            .map(|sub| {
                scope.spawn(move || {
                    loop {
                        let idx = c_ref.submit_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= total_cmds {
                            break;
                        }
                        let s = idx % cfg.sessions;
                        let submission = Submission {
                            agent_id: AgentId::new(format!("agent_cmd_{s:03}")).expect("agent"),
                            session_id: SessionId::new(format!("session_cmd_{s:03}"))
                                .expect("sess"),
                            idempotency_key: IdempotencyKey::new(format!("bench-cmd-key:{idx}"))
                                .expect("key"),
                            action: CommandAction::Input {
                                text: format!("bench command payload {idx}"),
                                tags: Vec::new(),
                            },
                        };
                        if let Err(e) = sub.submit(p_ref, &submission) {
                            record_err(&e, &c_ref.deadlocks, &c_ref.sub_err);
                        }
                    }
                })
            })
            .collect();
        let claim_hs: Vec<_> = workers
            .iter()
            .map(|(idx, part, name, cstore, _)| {
                let (idx, shard) = (*idx, BridgeShard::Partition(*part));
                scope.spawn(move || {
                    shard_claimer_loop(idx, shard, name, cstore, total_cmds, deadline, c_ref)
                })
            })
            .collect();
        for h in sub_hs {
            h.join().expect("submitter");
        }
        c.subs_done.store(true, Ordering::Release);
        let (mut all_ids, mut all_c, mut all_f, mut per) = (
            Vec::with_capacity(total_cmds),
            Vec::with_capacity(total_cmds),
            Vec::with_capacity(total_cmds),
            BTreeMap::new(),
        );
        for h in claim_hs {
            let (idx, ids, cl, fl) = h.join().expect("claimer");
            per.insert(format!("shard_{idx}"), ids.len());
            all_ids.extend(ids);
            all_c.extend(cl);
            all_f.extend(fl);
        }
        (all_ids, all_c, all_f, per)
    });
    let wall_ms = wall_t0.elapsed().as_secs_f64() * 1000.0;
    let mut unique = BTreeSet::new();
    let dup_claims = claimed_all.iter().filter(|id| !unique.insert(**id)).count();

    Ok(json!({
        "shards": cfg.shards, "sessions": cfg.sessions, "commands_target": total_cmds,
        "commands_claimed_unique": unique.len(), "duplicate_claims": dup_claims,
        "unclaimed_commands": total_cmds.saturating_sub(unique.len()),
        "wrong_shard_claims": c.wrong_shard.load(Ordering::Relaxed),
        "deadlocks": c.deadlocks.load(Ordering::Relaxed), "submit_errors": c.sub_err.load(Ordering::Relaxed),
        "claim_errors": c.claim_err.load(Ordering::Relaxed), "finish_errors": c.fin_err.load(Ordering::Relaxed),
        "per_shard_counts": by_shard, "wall_ms": wall_ms,
        "claims_per_sec": u64_to_f64(u64::try_from(unique.len()).unwrap_or(0)) / (wall_ms / 1000.0).max(1e-6),
        "claim_latency": latency_summary(&claim_lats), "finish_latency": latency_summary(&finish_lats),
    }))
}

fn format_utc_iso_ms(epoch_ms: i64) -> String {
    let clamped = epoch_ms.max(0);
    let (secs, millis) = (clamped / 1_000, clamped % 1_000);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        doy - (153 * mp + 2) / 5 + 1,
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

fn step_bridge(bridge: &mut Bridge) -> BenchResult<()> {
    let _ = bridge.work()?;
    let _ = bridge.poll()?;
    Ok(())
}

fn wait_bridge_started(
    bridge: &mut Bridge,
    store: &PostgresStore,
    mem: &MemoryStore,
    session_id: &SessionId,
    exec_id: &ExecutionId,
    scan_cursor: &mut GlobalPosition,
) -> BenchResult<(String, String, TerminalName, String)> {
    let (mut saw_started, mut native_pair) = (false, None::<(String, String)>);
    for _ in 0..500 {
        step_bridge(bridge)?;
        for_each_global_event(store, scan_cursor, 200, |rec| {
            if rec.event.session_id == *session_id
                && rec.event.execution_id.as_ref() == Some(exec_id)
            {
                match &rec.event.kind {
                    EventKind::ExecutionStarted { .. } => saw_started = true,
                    EventKind::NativeSessionStarted {
                        native_session_id,
                        transcript_path: Some(p),
                        ..
                    } => {
                        native_pair = Some((native_session_id.clone(), p.clone()));
                    }
                    _ => {}
                }
            }
        })?;
        if saw_started
            && let Some((native_id, tpath)) = &native_pair
            && let Some(launch) = mem.launches().into_iter().rev().find(|l| {
                l.environment
                    .iter()
                    .any(|(k, v)| k == "SPAWN_EXECUTION_ID" && v == exec_id.as_str())
            })
            && let Some(exit_file) = launch
                .environment
                .iter()
                .find(|(k, _)| k == "SPAWN_EXIT_FILE")
                .map(|(_, v)| v.clone())
        {
            return Ok((native_id.clone(), tpath.clone(), launch.terminal, exit_file));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err(format!("bridge did not start {exec_id} for {session_id}").into())
}

fn drive_bridge_execution(
    bridge: &mut Bridge,
    store: &PostgresStore,
    mem: &MemoryStore,
    archive: &LocalTranscriptArchive,
    task_id: i64,
    idx: usize,
    model_name: &str,
) -> BenchResult<SessionId> {
    let agent_id = AgentId::new(format!("agent_worker_attr{idx:03}_{task_id}"))?;
    let session_id = SessionId::new(format!("session_worker_attr{idx:03}_{task_id}"))?;
    let mut scan_cursor = drain_initial_events(store)?;
    let cmd_id = store.submit(
        &Principal::new("always-on-attr")?,
        &Submission {
            agent_id: agent_id.clone(),
            session_id: session_id.clone(),
            idempotency_key: IdempotencyKey::new(format!("attr-start:{task_id}:{idx}"))?,
            action: CommandAction::Start {
                engine: ENGINE.to_string(),
                prompt: format!("Work task {task_id} on {model_name}"),
                parent_session_id: None,
                from: None,
                model: Some(ModelProfile::Default),
                charter: None,
                model_label: None,
            },
        },
    )?;
    let exec_id = ExecutionId::for_command(cmd_id);
    mem.set_pane(&TerminalName::for_execution(&exec_id), "❯ ");
    let (native_sid, transcript_path, terminal, exit_file) =
        wait_bridge_started(bridge, store, mem, &session_id, &exec_id, &mut scan_cursor)?;

    let ts = format_utc_iso_ms(store.database_now_ms()?);
    mem.append_file(
        &transcript_path,
        &format!(
            "{{\"type\":\"assistant\",\"uuid\":\"u-tool-{idx}\",\"timestamp\":\"{ts}\",\"message\":{{\"id\":\"msg-t-{idx}-{task_id}\",\"model\":\"{model_name}\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu_{idx}_{task_id}\",\"name\":\"Edit\",\"input\":{{\"file_path\":\"src/task_{idx}.rs\"}}}}]}}}}\n\
             {{\"type\":\"assistant\",\"uuid\":\"u-msg-{idx}\",\"timestamp\":\"{ts}\",\"message\":{{\"id\":\"msg-u-{idx}-{task_id}\",\"model\":\"{model_name}\",\"content\":[{{\"type\":\"text\",\"text\":\"implemented task {task_id}\"}}],\"usage\":{{\"input_tokens\":4000,\"cache_creation_input_tokens\":2000,\"cache_read_input_tokens\":8000,\"output_tokens\":1200}}}}}}\n\
             {{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"u-turn-{idx}\"}}\n"
        ),
    );
    step_bridge(bridge)?;
    if archive.copies(&agent_id, &native_sid)?.is_empty() {
        return Err(
            format!("Bridge did not archive transcript for {agent_id} ({native_sid})").into(),
        );
    }
    mem.exit_on_next_check(&terminal, &exit_file, "0\n");
    for _ in 0..50 {
        step_bridge(bridge)?;
        if store
            .executions(&session_id)?
            .iter()
            .any(|e| e.execution_id == exec_id && e.ended_at.is_some())
        {
            return Ok(session_id);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err(format!("execution {exec_id} in {session_id} did not end cleanly").into())
}

#[derive(Default)]
struct AttributionGaps {
    counts: [usize; 8],
    tasks_fully_attributed: usize,
}

#[derive(Clone)]
struct RawTaskObservation {
    expected_task_id: i64,
    expected_session_id: String,
    task_fact_agent_id: Option<String>,
    exec_id: Option<String>,
    exec_duration_ms: Option<i64>,
    prov_exec_agent_id: Option<String>,
    started_event_agent_id: Option<String>,
    started_event_session_id: Option<String>,
    native_event_agent_id: Option<String>,
    native_event_session_id: Option<String>,
    native_sid: Option<String>,
    transcript_bytes: Vec<u8>,
    cost_task_row: Option<Value>,
    cost_exec_row: Option<Value>,
    landed_tasks: BTreeSet<i64>,
}

fn json_tokens(row: &Value) -> Option<[i64; 4]> {
    let t = row.get("tokens")?;
    Some([
        t.get("input")?.as_i64()?,
        t.get("output")?.as_i64()?,
        t.get("cache_write")?.as_i64()?,
        t.get("cache_read")?.as_i64()?,
    ])
}

fn parse_transcript_summary(bytes: &[u8]) -> Option<(usize, String, [i64; 4])> {
    if bytes.is_empty() || sha256_of(bytes).hex().is_empty() {
        return None;
    }
    let (mut model_opt, mut toks) = (None::<String>, [0_i64; 4]);
    for line in String::from_utf8_lossy(bytes).lines() {
        if let Some(norm) = ingest::claude_usage(line)
            && let EventKind::ModelUsage {
                model,
                input_tokens,
                output_tokens,
                cache_write_tokens,
                cache_read_tokens,
                ..
            } = norm.kind
        {
            if model_opt.as_ref().is_some_and(|prev| prev != &model) {
                return None;
            }
            model_opt = Some(model);
            for (slot, add) in toks.iter_mut().zip([
                input_tokens,
                output_tokens,
                cache_write_tokens,
                cache_read_tokens,
            ]) {
                *slot += i64::try_from(add).ok()?;
            }
        }
    }
    let model = model_opt?;
    (toks.iter().sum::<i64>() > 0).then_some((bytes.len(), model, toks))
}

fn evaluate_observation(obs: &RawTaskObservation, gaps: &mut AttributionGaps) -> Option<i64> {
    let (ce, ct) = (obs.cost_exec_row.as_ref(), obs.cost_task_row.as_ref());
    let disk = parse_transcript_summary(&obs.transcript_bytes);
    let checks = [
        [
            obs.task_fact_agent_id.as_deref(),
            obs.prov_exec_agent_id.as_deref(),
            obs.started_event_agent_id.as_deref(),
            obs.native_event_agent_id.as_deref(),
            ce.and_then(|r| r["agent"].as_str()),
        ]
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .is_some_and(|v| !v[0].is_empty() && v.iter().all(|a| *a == v[0])),
        obs.exec_id
            .as_deref()
            .zip(ce.and_then(|r| r["execution"].as_str()))
            .zip(obs.started_event_session_id.as_deref())
            .zip(obs.native_event_session_id.as_deref())
            .zip(obs.native_sid.as_deref())
            .is_some_and(|((((eid, ceid), ss), ns), native_id)| {
                !eid.is_empty()
                    && eid == ceid
                    && ss == obs.expected_session_id
                    && ns == obs.expected_session_id
                    && !native_id.is_empty()
            }),
        obs.expected_task_id > 0
            && ct.and_then(|r| r["task"].as_i64()) == Some(obs.expected_task_id)
            && ce.and_then(|r| r["task"].as_i64()) == Some(obs.expected_task_id),
        disk.as_ref()
            .map(|(_, m, _)| m.as_str())
            .zip(ce.and_then(|r| r["models"][0]["model"].as_str()))
            .is_some_and(|(dm, cm)| !dm.is_empty() && dm == cm),
        disk.as_ref()
            .is_some_and(|(len, _, t)| *len > 0 && t.iter().sum::<i64>() > 0),
        obs.exec_duration_ms.is_some_and(|ms| ms > 0),
        ct.and_then(|r| r["usd"].as_f64()).is_some_and(|u| u > 0.0)
            && ct.and_then(|r| r["unpriced_tokens"].as_i64()).unwrap_or(1) == 0
            && disk
                .as_ref()
                .map(|(_, _, t)| *t)
                .zip(ct.and_then(json_tokens))
                .zip(ce.and_then(json_tokens))
                .is_some_and(|((d, ctt), cet)| d == ctt && ctt == cet),
        obs.landed_tasks.contains(&obs.expected_task_id),
    ];
    for (slot, passed) in gaps.counts.iter_mut().zip(checks) {
        if !passed {
            *slot += 1;
        }
    }
    if checks.iter().all(|&p| p) {
        gaps.tasks_fully_attributed += 1;
    }
    obs.exec_duration_ms.filter(|&ms| ms > 0)
}

fn read_observed_lineage(
    store: &PostgresStore,
    archive: &LocalTranscriptArchive,
    task_id: i64,
    session_id: &SessionId,
    landed_tasks: &BTreeSet<i64>,
    cost_tasks: &BTreeMap<i64, &Value>,
    cost_execs: &BTreeMap<String, &Value>,
) -> BenchResult<RawTaskObservation> {
    let task_fact_agent_id = store
        .prov_task_facts(&[task_id])?
        .get(&task_id)
        .map(|f| f.agent_id.clone());
    let execs = store.executions(session_id)?;
    let ended = execs.iter().find(|e| e.ended_at.is_some());
    let exec_id = ended.map(|e| e.execution_id.as_str().to_string());
    let prov_exec_agent_id = match &exec_id {
        Some(id) => store
            .prov_execution_agents(std::slice::from_ref(id))?
            .remove(id),
        None => None,
    };
    let (mut s_ag, mut s_sid, mut n_ag, mut n_sid, mut native_id) = (None, None, None, None, None);
    if let Some(eid) = &exec_id {
        let mut cur = GlobalPosition(0);
        for_each_global_event(store, &mut cur, 500, |rec| {
            if rec.event.execution_id.as_ref().map(ExecutionId::as_str) != Some(eid.as_str()) {
                return;
            }
            match &rec.event.kind {
                EventKind::ExecutionStarted { .. } => {
                    s_ag = Some(rec.event.agent_id.as_str().to_string());
                    s_sid = Some(rec.event.session_id.as_str().to_string());
                }
                EventKind::NativeSessionStarted {
                    native_session_id, ..
                } => {
                    n_ag = Some(rec.event.agent_id.as_str().to_string());
                    n_sid = Some(rec.event.session_id.as_str().to_string());
                    native_id = Some(native_session_id.clone());
                }
                _ => {}
            }
        })?;
    }
    let mut transcript_bytes = Vec::new();
    if let (Some(ag), Some(ns)) = (prov_exec_agent_id.as_deref(), native_id.as_deref())
        && let Ok(agent) = AgentId::new(ag)
        && let Ok(copies) = archive.copies(&agent, ns)
    {
        for (i, &len) in copies.iter().enumerate() {
            if let Ok(chunk) =
                archive.read(&agent, ns, i, 0, usize::try_from(len).unwrap_or(usize::MAX))
            {
                transcript_bytes.extend_from_slice(&chunk);
            }
        }
    }
    Ok(RawTaskObservation {
        expected_task_id: task_id,
        expected_session_id: session_id.as_str().to_string(),
        task_fact_agent_id,
        exec_duration_ms: ended.and_then(|e| e.duration_ms),
        prov_exec_agent_id,
        started_event_agent_id: s_ag,
        started_event_session_id: s_sid,
        native_event_agent_id: n_ag,
        native_event_session_id: n_sid,
        native_sid: native_id,
        transcript_bytes,
        cost_task_row: cost_tasks.get(&task_id).copied().cloned(),
        cost_exec_row: exec_id
            .as_ref()
            .and_then(|id| cost_execs.get(id))
            .copied()
            .cloned(),
        exec_id,
        landed_tasks: landed_tasks.clone(),
    })
}

fn run_falsification(valid: &RawTaskObservation) -> (usize, usize) {
    let mutations: [fn(&mut RawTaskObservation); 12] = [
        |o| o.task_fact_agent_id = None,
        |o| o.started_event_agent_id = Some("wrong-started-agent".into()),
        |o| {
            if let Some(r) = o.cost_exec_row.as_mut() {
                r["agent"] = json!("wrong-cost-agent");
            }
        },
        |o| {
            if let Some(r) = o.cost_exec_row.as_mut() {
                r["execution"] = json!("exec-wrong");
            }
        },
        |o| o.native_event_session_id = Some("wrong-native-session".into()),
        |o| {
            if let Some(r) = o.cost_task_row.as_mut() {
                r["task"] = json!(null);
            }
        },
        |o| {
            if let Some(m) = o
                .cost_exec_row
                .as_mut()
                .and_then(|r| r["models"].as_array_mut())
                .and_then(|a| a.first_mut())
            {
                m["model"] = json!("claude-wrong-model");
            }
        },
        |o| o.transcript_bytes.clear(),
        |o| {
            let model = o
                .cost_exec_row
                .as_ref()
                .and_then(|r| r["models"][0]["model"].as_str())
                .unwrap_or("claude-opus-5-5");
            o.transcript_bytes.extend_from_slice(
                format!(
                    "{{\"type\":\"assistant\",\"uuid\":\"u-tamper\",\"timestamp\":\"2026-11-28T00:00:00.000Z\",\
                     \"message\":{{\"id\":\"msg-tamper\",\"model\":\"{model}\",\"content\":[{{\"type\":\"text\",\"text\":\"tamper\"}}],\
                     \"usage\":{{\"input_tokens\":1,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":0}}}}}}\n"
                ).as_bytes(),
            );
        },
        |o| o.exec_duration_ms = Some(0),
        |o| {
            if let Some(r) = o.cost_task_row.as_mut() {
                r["unpriced_tokens"] = json!(1);
            }
        },
        |o| {
            o.landed_tasks.remove(&o.expected_task_id);
        },
    ];
    let caught = mutations
        .iter()
        .filter(|mutate| {
            let mut m = valid.clone();
            mutate(&mut m);
            let mut g = AttributionGaps::default();
            let _ = evaluate_observation(&m, &mut g);
            g.tasks_fully_attributed == 0 && g.counts.iter().sum::<usize>() > 0
        })
        .count();
    (mutations.len(), caught)
}

fn run_attribution_tasks(
    store: &PostgresStore,
    archive: &LocalTranscriptArchive,
    cfg: &Config,
) -> BenchResult<Vec<(i64, SessionId)>> {
    let mission = store.mission_add(
        "Always-on Bridge attribution completeness benchmark",
        &json!(["/tmp/always-on-bench-source.git"]),
        "human",
    )?;
    store.mission_configure(mission, Some("/bench/gate"), "gate", None, None, &[])?;
    let pg_bridge = Arc::new(store.new_connection()?);
    let mem = Arc::new(MemoryStore::new("always-on-bench", Arc::new(SystemClock)));
    let mut bcfg = BridgeConfig::new("always-on-attr-bridge");
    bcfg.claude_projects = "/projects".into();
    bcfg.watch = Some(Arc::new(MemoryWatch::refusing()));
    let mut bridge = Bridge::new(pg_bridge.clone(), pg_bridge, mem.clone(), mem.clone(), bcfg)
        .with_transcript_archive(Arc::new(archive.clone()));
    bridge.recover()?;

    let models = ["claude-opus-5-5", "claude-sonnet-4-6"];
    let mut tasks = Vec::with_capacity(cfg.attribution_tasks);
    for idx in 0..cfg.attribution_tasks {
        let tid = store.task_assign_direct(
            mission,
            "ephemeral",
            &format!("attr{idx:03}"),
            &format!("Bridge attribution task {idx}"),
            "default",
            false,
            false,
            Some("claude"),
            None,
        )?;
        let sid = drive_bridge_execution(
            &mut bridge,
            store,
            &mem,
            archive,
            tid,
            idx,
            models[idx % models.len()],
        )?;
        tasks.push((tid, sid));
    }
    Ok(tasks)
}

fn verify_attribution_completeness(
    store: &PostgresStore,
    archive: &LocalTranscriptArchive,
    cfg: &Config,
) -> BenchResult<Value> {
    let window_start = store.database_now_ms()?.saturating_sub(60_000);
    let tasks = run_attribution_tasks(store, archive, cfg)?;
    let recorded_msgs = store.cost_record(&json!({
        "claude-fable-5-2": {"input": 8.0, "output": 40.0, "cache_write": 10.0, "cache_read": 0.2},
        "claude-opus-5-5": {"input": 4.0, "output": 20.0, "cache_write": 5.0, "cache_read": 0.2},
        "claude-sonnet-5-5": {"input": 2.0, "output": 10.0, "cache_write": 2.5, "cache_read": 0.1},
        "claude-opus-4-8": {"input": 5.0, "output": 25.0, "cache_write": 6.25, "cache_read": 0.5},
        "claude-opus-4-7": {"input": 5.0, "output": 25.0, "cache_write": 6.25, "cache_read": 0.5},
        "claude-opus-4-6": {"input": 5.0, "output": 25.0, "cache_write": 6.25, "cache_read": 0.5},
        "claude-sonnet-4-6": {"input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.3},
        "claude-sonnet-4-5": {"input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.3},
        "claude-haiku-4-5": {"input": 1.0, "output": 5.0, "cache_write": 1.25, "cache_read": 0.1},
    }))?;
    let window_end = store.database_now_ms()?.saturating_add(60_000);
    let cost = store.cost_window(window_start, window_end)?;
    for (idx, (tid, _)) in tasks.iter().enumerate() {
        store.task_delivered(*tid, i64::try_from(idx + 1)?)?;
        let (commit_hex, base_hex) = (
            format!("{:040x}", idx + 1),
            format!("{:040x}", idx + 10_000),
        );
        let _ = store.task_reported_with(*tid, "done", Some(&commit_hex))?;
        let _ = store.integrator_record(&json!({"type": "task.gated", "id": tid, "revision": 0, "verdict": "accepted", "base": base_hex, "candidate": commit_hex}))?;
        let _ = store.integrator_record(&json!({"type": "task.landed", "id": tid, "revision": 0, "from": base_hex, "to": commit_hex}))?;
    }

    let facts = store.scorecard_facts(window_end)?;
    let landed: BTreeSet<i64> = facts["control"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["type"] == "task.landed")
        .filter_map(|r| r["id"].as_i64())
        .collect();
    let cost_execs: BTreeMap<String, &Value> = cost["executions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["execution"].as_str().map(|id| (id.to_string(), r)))
        .collect();
    let cost_tasks: BTreeMap<i64, &Value> = cost["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["task"].as_i64().map(|id| (id, r)))
        .collect();

    let (mut gaps, mut work_ms, mut sample) = (AttributionGaps::default(), 0_i64, None);
    for (tid, sid) in &tasks {
        let obs =
            read_observed_lineage(store, archive, *tid, sid, &landed, &cost_tasks, &cost_execs)?;
        if sample.is_none() {
            sample = Some(obs.clone());
        }
        if let Some(ms) = evaluate_observation(&obs, &mut gaps) {
            work_ms = work_ms.saturating_add(ms);
        }
    }
    let (neg_total, neg_caught) =
        run_falsification(sample.as_ref().ok_or("no observed attribution task")?);
    let total_tasks = tasks.len();
    let pct = if total_tasks == 0 {
        0.0
    } else {
        (u64_to_f64(u64::try_from(gaps.tasks_fully_attributed).unwrap_or(0)) * 100.0)
            / u64_to_f64(u64::try_from(total_tasks).unwrap_or(1))
    };

    Ok(json!({
        "bridge_driven": true, "tasks_total": total_tasks, "tasks_fully_attributed": gaps.tasks_fully_attributed,
        "attribution_gaps": gaps.counts.iter().sum::<usize>(), "completeness_pct": pct,
        "recorded_usage_messages": recorded_msgs, "total_work_duration_ms": work_ms,
        "total_tokens": json_tokens(&cost["total"]).map_or(0, |t| t.iter().sum::<i64>()),
        "total_cost_usd": cost["total"]["usd"].as_f64().unwrap_or(0.0),
        "unpriced_tokens": cost["total"]["unpriced_tokens"].as_i64().unwrap_or(0),
        "negative_cases_total": neg_total, "negative_cases_caught": neg_caught,
        "field_sources": {
            "agent_id": "mission_tasks(prov_task_facts) == spawn_events(prov_execution_agents & ExecutionStarted & NativeSessionStarted) == cost_window.executions[].agent",
            "execution_id": "bridge_executions(executions) == spawn_events(ExecutionStarted & NativeSessionStarted session) == cost_window.executions[].execution",
            "task_id": "mission_tasks(prov_task_facts) == cost_window.tasks[].task == cost_window.executions[].task",
            "model_label": "LocalTranscriptArchive(ingest::claude_usage) == cost_window.executions[].models[].model",
            "transcript_ref": "spawn_events(NativeSessionStarted) -> LocalTranscriptArchive on-disk bytes + token parity",
            "duration_ms": "bridge_executions(executions[].duration_ms > 0)",
            "cost_or_tokens": "cost_window.tasks[](usd > 0, unpriced_tokens == 0) == LocalTranscriptArchive tokens",
            "landing_record": "scorecard_facts(control[].type == task.landed)"
        },
        "field_gaps": {
            "agent_id": gaps.counts[0], "execution_id": gaps.counts[1], "task_id": gaps.counts[2],
            "model_label": gaps.counts[3], "transcript_ref": gaps.counts[4], "duration_ms": gaps.counts[5],
            "cost_or_tokens": gaps.counts[6], "landing_record": gaps.counts[7],
        }
    }))
}

fn parse_pg_env(url: &str) -> BenchResult<Vec<(String, String)>> {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .ok_or("database URL must start with postgres:// or postgresql://")?;
    let (before_q, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth, db) = before_q.split_once('/').unwrap_or((before_q, ""));
    let mut envs = BTreeMap::new();
    let mut set = |k: &str, v: &str| {
        if !v.is_empty() {
            envs.insert(k.to_string(), v.to_string());
        }
    };
    let hp = match auth.rsplit_once('@') {
        Some((ui, hp)) => {
            match ui.split_once(':') {
                Some((u, p)) => {
                    set("PGUSER", u);
                    set("PGPASSWORD", p);
                }
                None => set("PGUSER", ui),
            }
            hp
        }
        None => auth,
    };
    match hp.rsplit_once(':').filter(|_| !hp.ends_with(']')) {
        Some((h, p)) => {
            set("PGHOST", h.trim_matches(['[', ']']));
            set("PGPORT", p);
        }
        None => set("PGHOST", hp.trim_matches(['[', ']'])),
    }
    set("PGDATABASE", db);
    for (k, v) in query.split('&').filter_map(|p| p.split_once('=')) {
        match k {
            "host" => set("PGHOST", v),
            "port" => set("PGPORT", v),
            "dbname" => set("PGDATABASE", v),
            "user" => set("PGUSER", v),
            "password" => set("PGPASSWORD", v),
            "sslmode" => set("PGSSLMODE", v),
            _ => {}
        }
    }
    set("PGCONNECT_TIMEOUT", "5");
    Ok(envs.into_iter().collect())
}

struct BenchSchemaGuard {
    url: String,
    schema: String,
}

impl Drop for BenchSchemaGuard {
    fn drop(&mut self) {
        let Ok(pg_envs) = parse_pg_env(&self.url) else {
            return;
        };
        let sql = format!(
            "SET lock_timeout = '5s'; DROP SCHEMA IF EXISTS {} CASCADE;",
            self.schema
        );
        match psql_cmd(&pg_envs, &["-X", "-q", "-v", "ON_ERROR_STOP=1", "-c", &sql]).output() {
            Ok(out) if !out.status.success() => eprintln!(
                "always_on_control_plane_bench: schema cleanup warning for {}: {}",
                self.schema,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(err) => eprintln!(
                "always_on_control_plane_bench: schema cleanup skipped for {}: {err}",
                self.schema
            ),
            Ok(_) => {}
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn run(cfg: &Config) -> BenchResult<Value> {
    let bench_url = env::var("SPAWN_BENCH_DATABASE_URL")?;
    let schema = format!("spawn_always_on_{}_{:x}", std::process::id(), epoch_nanos());
    let _guard = BenchSchemaGuard {
        url: bench_url.clone(),
        schema: schema.clone(),
    };
    let base = PostgresStore::connect_in_schema_with_options(
        &bench_url,
        &schema,
        &ConnectOptions::default(),
    )?;
    let scratch = ScratchArchive::new(cfg.archive_root.clone())?;
    let archive = LocalTranscriptArchive::new(scratch.0.clone());

    let event_log = run_event_log_stress(&base, &bench_url, &schema, cfg)?;
    let shard_claims = run_shard_claim_stress(&base, cfg)?;
    let attribution = verify_attribution_completeness(&base, &archive, cfg)?;
    drop(base);

    Ok(json!({
        "schema_version": 1, "benchmark": "always-on-control-plane",
        "created_at_ms": u64::try_from(epoch_nanos() / 1_000_000).unwrap_or(u64::MAX),
        "config": {
            "sessions": cfg.sessions, "events_per_session": cfg.events_per_session, "shards": cfg.shards,
            "commands_per_session": cfg.commands_per_session, "writer_pool": cfg.writer_pool,
            "attribution_tasks": cfg.attribution_tasks,
        },
        "dimension_b_pg16": { "event_log_xid8": event_log, "sharded_bridge_claim": shard_claims },
        "dimension_c_attribution": attribution,
    }))
}

fn main() {
    match parse_config() {
        Ok(None) => print!("{USAGE}"),
        Ok(Some(cfg)) => match run(&cfg) {
            Ok(report) => println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("JSON report")
            ),
            Err(err) => {
                eprintln!("always_on_control_plane_bench: {err}");
                std::process::exit(1);
            }
        },
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    }
}

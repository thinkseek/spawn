//! `spawn scratch sweep`: safe fd-anchored reclamation of landed build dirs and finished worker `target`s.

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};

use crate::scratch_owner::{Claim, build_path_ok, claim_in};

pub(crate) const EXCUSED: [&str; 1] = ["(sd-pam)"];
const TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
pub(crate) const TERMINAL: [&str; 3] = ["accepted", "landed", "cancelled"];
pub(crate) const WORKER_PREFIX: &str = "agent_worker_";
const WORKER_BUILD: &str = "target";
const USER_HZ: u64 = 100;
const USAGE: &str = "usage: spawn scratch sweep [--excuse <pid>:<start ticks>]... \
                     [--apply --expect-digest <digest>]";
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Digested,
    InUse,
    Opened,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    excuses: Vec<(u32, u64)>,
    expect: Option<String>,
}

fn pair(text: &str) -> Option<(u32, u64)> {
    let (pid, ticks) = text.split_once(':')?;
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(ticks))
        .then(|| Some((pid.parse().ok()?, ticks.parse().ok()?)))
        .flatten()
}

fn args(words: &[String]) -> Result<Args, String> {
    let (mut apply, mut parsed, mut iter) = (false, Args::default(), words.iter());
    while let Some(word) = iter.next() {
        match word.as_str() {
            "--apply" if !apply => apply = true,
            "--expect-digest" if parsed.expect.is_none() => {
                parsed.expect = Some(
                    iter.next()
                        .ok_or_else(|| format!("--expect-digest needs a value\n{USAGE}"))?
                        .clone(),
                );
            }
            "--excuse" => {
                let v = iter
                    .next()
                    .ok_or_else(|| format!("--excuse needs a value\n{USAGE}"))?;
                parsed.excuses.push(
                    pair(v).ok_or_else(|| format!("--excuse is <pid>:<start ticks>, not '{v}'"))?,
                );
            }
            "--apply" | "--expect-digest" => return Err(format!("{word} is given twice")),
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    if apply != parsed.expect.is_some() {
        return Err("--apply and --expect-digest go together: --apply acts only on the list read, by the digest it ends with".to_string());
    }
    parsed.excuses.sort_unstable();
    parsed.excuses.dedup();
    Ok(parsed)
}

pub(crate) fn command(words: &[String]) -> Result<i32, String> {
    let args = args(words)?;
    let read = crate::serve::core_lines::claimed_scratch(crate::verify::now_ms())
        .map_err(|w| format!("{w}; nothing removed"))?;
    let root =
        crate::env_value("SPAWN_WORKSPACE_ROOT").map(|r| spawn_host::canonical_root(Path::new(&r)));
    let found = root.as_deref().map(worker_folders).unwrap_or_default();
    let store = if found.is_empty() {
        None
    } else {
        Some(crate::open_store().map_err(|w| {
            format!(
                "the store cannot be opened: {}; nothing removed",
                crate::alerts::scrub(&w)
            )
        })?)
    };
    let reread = |agent: &str| -> Result<Worker, String> {
        let store = store
            .as_ref()
            .ok_or_else(|| "the store is not open".to_string())?;
        worker_of(&label_facts(store)?, agent, |s| session_runs(store, s))
    };
    let mut workers = Vec::new();
    if let Some(store) = &store {
        let facts = label_facts(store).map_err(|w| format!("{w}; nothing removed"))?;
        for folder in found {
            let agent = folder_agent(&folder).unwrap_or_default().to_string();
            let w = worker_of(&facts, &agent, |s| session_runs(store, s))
                .map_err(|w| format!("{w}; nothing removed"))?;
            workers.push((folder, w));
        }
    }
    let inputs = Inputs {
        folders: &read.folders,
        landed: &read.landed,
        workers: &workers,
        reread: &reread,
        proc_root: Path::new("/proc"),
        uid: spawn_host::process::current_uid(),
    };
    if root.is_none() {
        println!("workers\tnot read: SPAWN_WORKSPACE_ROOT is not set");
    }
    sweep(&inputs, &args, &|_, _| {}, &mut |l| println!("{l}"))
}

fn folder_agent(folder: &Path) -> Option<&str> {
    folder
        .file_name()?
        .to_str()
        .filter(|n| n.starts_with(WORKER_PREFIX) && n.len() > WORKER_PREFIX.len())
}

pub(crate) fn worker_folders(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let archive = crate::storage::archive_path(root);
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            folder_agent(p).is_some()
                && p.as_path() != archive
                && std::fs::symlink_metadata(p)
                    .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                && std::fs::symlink_metadata(p.join(WORKER_BUILD)).is_ok()
        })
        .collect();
    found.sort();
    found
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerTask {
    pub(crate) id: i64,
    pub(crate) kind: String,
    pub(crate) state: String,
    pub(crate) session: String,
    pub(crate) created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worker {
    pub(crate) agent: String,
    pub(crate) tasks: Vec<WorkerTask>,
    pub(crate) live: Vec<String>,
}

impl Worker {
    fn line(&self) -> String {
        let tasks: Vec<_> = self
            .tasks
            .iter()
            .map(|t| serde_json::json!({"id": t.id, "kind": t.kind, "state": t.state, "session": t.session, "created_ms": t.created_ms}))
            .collect();
        serde_json::json!({"agent": self.agent, "tasks": tasks, "live": self.live}).to_string()
    }

    fn created_ms(&self) -> i64 {
        self.tasks
            .iter()
            .map(|t| t.created_ms)
            .min()
            .unwrap_or(i64::MIN)
    }

    fn stays(&self) -> Option<String> {
        if self.tasks.is_empty() {
            return Some("the store knows no task of it".to_string());
        }
        if let Some(t) = self.tasks.iter().find(|t| t.kind != "ephemeral") {
            return Some(format!("task {} is {}, not ephemeral", t.id, t.kind));
        }
        if let Some(t) = self
            .tasks
            .iter()
            .find(|t| !TERMINAL.contains(&t.state.as_str()))
        {
            return Some(format!("task {} is {}", t.id, t.state));
        }
        self.live
            .first()
            .map(|s| format!("an execution of {s} still runs"))
    }
}

pub(crate) fn worker_of(
    facts: &serde_json::Value,
    agent: &str,
    runs: impl Fn(&str) -> Result<bool, String>,
) -> Result<Worker, String> {
    let missions = facts["missions"]
        .as_array()
        .ok_or_else(|| "the store's label facts have no missions".to_string())?;
    let mut tasks: Vec<WorkerTask> = Vec::new();
    for task in missions
        .iter()
        .filter_map(|m| m["tasks"].as_array())
        .flatten()
        .filter(|t| t["agent_id"] == agent)
    {
        let id = task["id"]
            .as_i64()
            .ok_or_else(|| format!("a task of {agent} has no id"))?;
        if tasks.iter().any(|k| k.id == id) {
            continue;
        }
        let s = |f: &str| task[f].as_str().unwrap_or_default().to_string();
        tasks.push(WorkerTask {
            id,
            kind: s("kind"),
            state: s("state"),
            session: s("session_id"),
            created_ms: task["created_at_ms"].as_i64().unwrap_or(i64::MIN),
        });
    }
    tasks.sort_by_key(|t| t.id);
    let (mut live, mut asked) = (Vec::new(), Vec::new());
    for t in &tasks {
        if !t.session.is_empty() && !asked.contains(&t.session.as_str()) {
            asked.push(t.session.as_str());
            if runs(&t.session)? {
                live.push(t.session.clone());
            }
        }
    }
    Ok(Worker {
        agent: agent.to_string(),
        tasks,
        live,
    })
}

fn label_facts(store: &spawn_postgres::PostgresStore) -> Result<serde_json::Value, String> {
    store.label_facts().map_err(|e| {
        format!(
            "the store's tasks cannot be read: {}",
            crate::alerts::scrub(&e.to_string())
        )
    })
}

fn session_runs(store: &spawn_postgres::PostgresStore, session: &str) -> Result<bool, String> {
    let id = spawn_core::id::SessionId::new(session.to_string())
        .map_err(|e| format!("session {session}: {e}"))?;
    let execs = store.executions(&id).map_err(|e| {
        format!(
            "the executions of {session} cannot be read: {}",
            crate::alerts::scrub(&e.to_string())
        )
    })?;
    Ok(execs.iter().any(|e| e.ended_at.is_none()))
}

pub(crate) struct Inputs<'a> {
    pub(crate) folders: &'a [(PathBuf, Claim)],
    pub(crate) landed: &'a [(i64, i64)],
    pub(crate) workers: &'a [(PathBuf, Worker)],
    pub(crate) reread: &'a dyn Fn(&str) -> Result<Worker, String>,
    pub(crate) proc_root: &'a Path,
    pub(crate) uid: u32,
}

#[derive(Debug, Clone, Copy)]
enum Owner<'a> {
    Claim(&'a Claim),
    Worker(&'a Worker),
}

struct Row<'a> {
    folder: &'a Path,
    owner: Owner<'a>,
    path: PathBuf,
    parts: Vec<&'a OsStr>,
    build: &'a str,
}

impl Row<'_> {
    fn who(&self) -> String {
        match self.owner {
            Owner::Claim(c) => format!("{} {}", c.agent, c.objective),
            Owner::Worker(w) => {
                let ts: Vec<_> = w
                    .tasks
                    .iter()
                    .map(|t| format!("task {} {}", t.id, t.state))
                    .collect();
                if ts.is_empty() {
                    w.agent.clone()
                } else {
                    format!("{} {}", w.agent, ts.join(", "))
                }
            }
        }
    }

    fn owned(&self) -> String {
        match self.owner {
            Owner::Claim(c) => format!("claim {}", hex(&Sha256::digest(c.line().as_bytes()))),
            Owner::Worker(w) => format!("worker {}", hex(&Sha256::digest(w.line().as_bytes()))),
        }
    }

    fn created_ms(&self) -> i64 {
        match self.owner {
            Owner::Claim(c) => c.created_ms,
            Owner::Worker(w) => w.created_ms(),
        }
    }

    fn stays(&self, why: &str) -> String {
        format!("stays\t{}\t{}: {why}", self.path.display(), self.who())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Judged {
    bytes: u64,
    ids: Vec<(u64, u64)>,
    excused: Vec<(u32, String)>,
}

fn would_remove(row: &Row, judged: &Judged) -> String {
    let ids: Vec<_> = judged.ids.iter().map(|(d, i)| format!("{d}:{i}")).collect();
    format!(
        "would-remove\t{}\t{}\t{}\tids {}\t{}",
        row.path.display(),
        judged.bytes,
        row.who(),
        ids.join(","),
        row.owned()
    )
}

fn excused_lines(row: &Row, judged: &Judged) -> Vec<String> {
    let kind = match row.owner {
        Owner::Claim(_) => "claim",
        Owner::Worker(_) => "task",
    };
    judged
        .excused
        .iter()
        .map(|(pid, comm)| {
            format!(
                "excused\t{}\tprocess {pid} {comm}: cannot be read, started before the {kind}",
                row.path.display()
            )
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn digest(rows: &[String], excuses: &[(u32, u64)]) -> String {
    let mut lines = rows.to_vec();
    lines.extend(excuses.iter().map(|(p, t)| format!("excuse\t{p}:{t}")));
    lines.sort();
    let mut h = Sha256::new();
    for l in &lines {
        h.update(l.as_bytes());
        h.update(b"\n");
    }
    hex(&h.finalize())
}

fn sweep(
    inputs: &Inputs,
    args: &Args,
    hook: &dyn Fn(Stage, &Path),
    out: &mut dyn FnMut(String),
) -> Result<i32, String> {
    let procs = snapshot(inputs.proc_root).map_err(|w| format!("{w}; nothing removed"))?;
    let unreadable: Vec<&Process> = procs
        .list
        .iter()
        .filter(|p| p.uses.is_none() && p.uid.is_none_or(|u| u == inputs.uid))
        .collect();
    for &(pid, ticks) in &args.excuses {
        if !unreadable
            .iter()
            .any(|p| p.pid == pid && p.start == Some(ticks))
        {
            return Err(format!(
                "--excuse {pid}:{ticks} is no unreadable process of yours running now; nothing removed"
            ));
        }
    }
    let mut first: Vec<String> = unreadable
        .iter()
        .map(|p| {
            let start = p.start.map_or("?".to_string(), |s| s.to_string());
            let word = if p.start.is_some_and(|s| args.excuses.contains(&(p.pid, s))) {
                "excuse"
            } else {
                "unreadable"
            };
            format!("{word}\t{}:{start}\t{}", p.pid, p.comm)
        })
        .collect();
    first.sort_by_key(|l| !l.starts_with("excuse\t"));
    let rows = rows(inputs.folders, inputs.workers);
    let now = crate::verify::now_ms();
    let listed: Vec<Result<Judged, String>> = rows
        .iter()
        .map(|row| {
            let (judged, owner) = examine(row, inputs.landed, now)?;
            match in_use(&row.path, owner, row.created_ms(), &procs, &args.excuses) {
                Proof::Used(w) => Err(w),
                Proof::Free(allowed) => Ok(Judged {
                    excused: allowed,
                    ..judged
                }),
            }
        })
        .collect();
    let would: Vec<String> = rows
        .iter()
        .zip(&listed)
        .filter_map(|(r, j)| Some(would_remove(r, j.as_ref().ok()?)))
        .collect();
    let digest = digest(&would, &args.excuses);
    let Some(expect) = &args.expect else {
        first.into_iter().for_each(&mut *out);
        let mut bytes = 0_u64;
        for (row, judged) in rows.iter().zip(&listed) {
            match judged {
                Ok(j) => {
                    excused_lines(row, j).into_iter().for_each(&mut *out);
                    out(would_remove(row, j));
                    bytes = bytes.saturating_add(j.bytes);
                }
                Err(why) => out(row.stays(why)),
            }
        }
        out(format!(
            "would remove (print only; nothing removed) {} build path(s), {bytes} bytes",
            would.len()
        ));
        out(format!("digest\t{digest}"));
        return Ok(0);
    };
    if *expect != digest {
        return Err(format!(
            "the list is not the one read (its digest is now {digest}); nothing removed"
        ));
    }
    first.into_iter().for_each(&mut *out);
    hook(Stage::Digested, Path::new(""));
    Ok(apply(&rows, &listed, inputs, &args.excuses, hook, out))
}

fn apply(
    rows: &[Row],
    listed: &[Result<Judged, String>],
    inputs: &Inputs,
    excuses: &[(u32, u64)],
    hook: &dyn Fn(Stage, &Path),
    out: &mut dyn FnMut(String),
) -> i32 {
    let (mut count, mut bytes, mut failed) = (0_u64, 0_u64, false);
    for (row, judged) in rows.iter().zip(listed) {
        let Ok(judged) = judged else {
            out(row.stays(judged.as_ref().unwrap_err()));
            continue;
        };
        let again = match rejudge(row, inputs, excuses, hook) {
            Ok(a) => a,
            Err(why) => {
                out(row.stays(&why));
                continue;
            }
        };
        excused_lines(row, &again).into_iter().for_each(&mut *out);
        if again.bytes != judged.bytes || again.ids != judged.ids {
            out(row.stays("changed since the list"));
            continue;
        }
        match remove(row, &judged.ids, hook) {
            Ok(()) => {
                out(format!(
                    "removed\t{}\t{}\t{}",
                    row.path.display(),
                    judged.bytes,
                    row.who()
                ));
                count += 1;
                bytes = bytes.saturating_add(judged.bytes);
            }
            Err(Removal::PathChanged) => out(row.stays("its path changed")),
            Err(Removal::Failed(why)) => {
                failed = true;
                out(format!(
                    "failed\t{}\t{}: {why}",
                    row.path.display(),
                    row.who()
                ));
            }
        }
    }
    out(format!("removed {count} build path(s), {bytes} bytes"));
    i32::from(failed)
}

fn rows<'a>(folders: &'a [(PathBuf, Claim)], workers: &'a [(PathBuf, Worker)]) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    for (folder, claim) in folders {
        let mut seen = Vec::new();
        for build in &claim.build {
            if !seen.contains(&build.as_str()) {
                seen.push(build.as_str());
                rows.push(Row {
                    folder,
                    owner: Owner::Claim(claim),
                    path: folder.join(build),
                    parts: Path::new(build)
                        .components()
                        .map(Component::as_os_str)
                        .collect(),
                    build,
                });
            }
        }
    }
    for (folder, worker) in workers {
        let path = folder.join(WORKER_BUILD);
        if !rows.iter().any(|r| r.path == path) {
            rows.push(Row {
                folder,
                owner: Owner::Worker(worker),
                path,
                parts: vec![OsStr::new(WORKER_BUILD)],
                build: WORKER_BUILD,
            });
        }
    }
    rows
}

fn rejudge(
    row: &Row,
    inputs: &Inputs,
    excuses: &[(u32, u64)],
    hook: &dyn Fn(Stage, &Path),
) -> Result<Judged, String> {
    match row.owner {
        Owner::Claim(claim) => {
            if claim_in(row.folder).as_ref() != Some(claim) {
                return Err("its claim changed".to_string());
            }
        }
        Owner::Worker(worker) => match (inputs.reread)(&worker.agent) {
            Ok(now) if now == *worker => {}
            Ok(_) => return Err("its tasks changed".to_string()),
            Err(w) => return Err(format!("its tasks cannot be read again: {w}")),
        },
    }
    let (judged, owner) = examine(row, inputs.landed, crate::verify::now_ms())?;
    hook(Stage::InUse, &row.path);
    let procs = snapshot(inputs.proc_root).map_err(|w| format!("in use unknown: {w}"))?;
    match in_use(&row.path, owner, row.created_ms(), &procs, excuses) {
        Proof::Used(w) => Err(w),
        Proof::Free(allowed) => Ok(Judged {
            excused: allowed,
            ..judged
        }),
    }
}

fn examine(row: &Row, landed: &[(i64, i64)], now: i64) -> Result<(Judged, u32), String> {
    match row.owner {
        Owner::Claim(c) => {
            if c.lease_until_ms > now {
                return Err("lease runs".to_string());
            }
            if !c.pair().is_some_and(|p| landed.contains(&p)) {
                return Err("not landed".to_string());
            }
        }
        Owner::Worker(w) => {
            if let Some(why) = w.stays() {
                return Err(why);
            }
            if row
                .path
                .components()
                .any(|p| p.as_os_str() == OsStr::new(crate::storage::ARCHIVE))
            {
                return Err("under the transcript archive".to_string());
            }
        }
    }
    if !build_path_ok(row.build) {
        return Err("not a build path".to_string());
    }
    let folder = std::fs::symlink_metadata(row.folder)
        .map_err(|e| format!("{}: {e}", row.folder.display()))?;
    if folder.file_type().is_symlink() || !folder.is_dir() {
        return Err("its path changed".to_string());
    }
    let dev = folder.dev();
    let (mut ids, mut at, mut owner) = (
        vec![(dev, folder.ino())],
        row.folder.to_path_buf(),
        folder.uid(),
    );
    for part in &row.parts {
        at.push(part);
        let meta = match std::fs::symlink_metadata(&at) {
            Ok(m) => m,
            Err(e) if gone(&e) => return Err("not there".to_string()),
            Err(e) => return Err(format!("{}: {e}", at.display())),
        };
        if meta.file_type().is_symlink() {
            return Err(format!("{} is a symlink", at.display()));
        }
        if !meta.is_dir() {
            return Err(format!("{} is not a directory", at.display()));
        }
        if meta.dev() != dev {
            return Err(format!("{} is on another device", at.display()));
        }
        ids.push((meta.dev(), meta.ino()));
        owner = meta.uid();
    }
    if !tagged(&at) {
        return Err("no CACHEDIR.TAG".to_string());
    }
    Ok((
        Judged {
            bytes: size(&at, dev)?,
            ids,
            excused: Vec::new(),
        },
        owner,
    ))
}

fn tagged(dir: &Path) -> bool {
    let tag = dir.join("CACHEDIR.TAG");
    if !std::fs::symlink_metadata(&tag).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut head = Vec::new();
    std::fs::File::open(&tag)
        .and_then(|f| f.take(TAG_SIGNATURE.len() as u64).read_to_end(&mut head))
        .is_ok_and(|_| head == TAG_SIGNATURE)
}

fn size(dir: &Path, dev: u64) -> Result<u64, String> {
    let (mut bytes, mut pending) = (0_u64, vec![dir.to_path_buf()]);
    while let Some(next) = pending.pop() {
        for child in std::fs::read_dir(&next).map_err(|e| format!("{}: {e}", next.display()))? {
            let path = child
                .map_err(|e| format!("{}: {e}", next.display()))?
                .path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                return Err(format!("{} is a transcript", path.display()));
            }
            if path.file_name().is_some_and(|n| n == ".git") {
                return Err(format!("{} is a git repository's", path.display()));
            }
            let meta =
                std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if meta.dev() != dev {
                return Err(format!("{} is on another device", path.display()));
            }
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    Ok(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cwd,
    Root,
    Exe,
    File,
    Mapping,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Cwd => "cwd",
            Kind::Root => "root",
            Kind::Exe => "exe",
            Kind::File => "open file",
            Kind::Mapping => "mapping",
        }
    }
}

#[derive(Debug, Clone)]
struct Process {
    pid: u32,
    uid: Option<u32>,
    start: Option<u64>,
    comm: String,
    uses: Option<Vec<(Kind, PathBuf)>>,
}

#[derive(Debug, Clone)]
struct Procs {
    btime: Option<u64>,
    list: Vec<Process>,
}

fn gone(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

fn snapshot(root: &Path) -> Result<Procs, String> {
    let entries =
        std::fs::read_dir(root).map_err(|e| format!("{} cannot be read: {e}", root.display()))?;
    let btime = std::fs::read_to_string(root.join("stat"))
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
        });
    let mut list: Vec<_> = entries
        .flatten()
        .filter_map(|e| process(&e.path(), e.file_name().to_str()?.parse().ok()?))
        .collect();
    list.sort_by_key(|p| p.pid);
    Ok(Procs { btime, list })
}

fn process(dir: &Path, pid: u32) -> Option<Process> {
    let uid = match std::fs::read_to_string(dir.join("status")) {
        Ok(t) => t.lines().find_map(|l| {
            l.strip_prefix("Uid:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        }),
        Err(e) if gone(&e) => return None,
        Err(_) => None,
    };
    let start = std::fs::read_to_string(dir.join("stat"))
        .ok()
        .and_then(|s| spawn_host::process::start_time_of(&s));
    let comm = std::fs::read_to_string(dir.join("comm")).map_or_else(
        |_| "?".to_string(),
        |c| c.trim_end_matches('\n').to_string(),
    );
    let uses = uses(dir);
    if uses.is_none() && std::fs::symlink_metadata(dir).is_err() {
        return None;
    }
    Some(Process {
        pid,
        uid,
        start,
        comm,
        uses,
    })
}

fn uses(dir: &Path) -> Option<Vec<(Kind, PathBuf)>> {
    let mut found = Vec::new();
    for (name, kind) in [("cwd", Kind::Cwd), ("root", Kind::Root), ("exe", Kind::Exe)] {
        match std::fs::read_link(dir.join(name)) {
            Ok(p) => found.push((kind, p)),
            Err(e) if gone(&e) => {}
            Err(_) => return None,
        }
    }
    match std::fs::read_dir(dir.join("fd")) {
        Ok(fds) => {
            for fd in fds.flatten() {
                match std::fs::read_link(fd.path()) {
                    Ok(p) => found.push((Kind::File, p)),
                    Err(e) if gone(&e) => {}
                    Err(_) => return None,
                }
            }
        }
        Err(e) if gone(&e) => {}
        Err(_) => return None,
    }
    match std::fs::read(dir.join("maps")) {
        Ok(text) => found.extend(
            text.split(|&b| b == b'\n')
                .filter_map(mapped)
                .map(|p| (Kind::Mapping, p)),
        ),
        Err(e) if gone(&e) => {}
        Err(_) => return None,
    }
    Some(found)
}

fn mapped(line: &[u8]) -> Option<PathBuf> {
    let mut rest = line;
    for _ in 0..5 {
        rest = &rest[rest.iter().position(|&b| b != b' ')?..];
        rest = &rest[rest.iter().position(|&b| b == b' ')?..];
    }
    let path = &rest[rest.iter().position(|&b| b != b' ')?..];
    path.starts_with(b"/")
        .then(|| PathBuf::from(OsStr::from_bytes(path)))
}

fn under(seen: &Path, path: &Path) -> bool {
    let b = seen.as_os_str().as_bytes();
    Path::new(OsStr::from_bytes(
        b.strip_suffix(b" (deleted)").unwrap_or(b),
    ))
    .starts_with(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Proof {
    Free(Vec<(u32, String)>),
    Used(String),
}

fn in_use(
    path: &Path,
    owner: u32,
    created_ms: i64,
    procs: &Procs,
    excuses: &[(u32, u64)],
) -> Proof {
    let (mut unknown, mut by_name) = (None, Vec::new());
    for p in &procs.list {
        let Some(uses) = &p.uses else {
            if p.uid.is_some_and(|u| u != owner)
                || p.start.is_some_and(|s| excuses.contains(&(p.pid, s)))
            {
                continue;
            }
            let before = p
                .start
                .zip(procs.btime)
                .is_some_and(|(s, bt)| started_ms(bt, s) < created_ms);
            if before && EXCUSED.contains(&p.comm.as_str()) {
                by_name.push((p.pid, p.comm.clone()));
                continue;
            }
            unknown.get_or_insert_with(|| {
                format!(
                    "in use unknown: process {} ({}) of its owner cannot be read",
                    p.pid, p.comm
                )
            });
            continue;
        };
        if let Some((kind, _)) = uses.iter().find(|(_, seen)| under(seen, path)) {
            return Proof::Used(format!("in use: process {}'s {}", p.pid, kind.word()));
        }
    }
    unknown.map_or(Proof::Free(by_name), Proof::Used)
}

fn started_ms(btime: u64, ticks: u64) -> i64 {
    i64::try_from(
        btime
            .saturating_mul(1000)
            .saturating_add(ticks.saturating_mul(1000 / USER_HZ)),
    )
    .unwrap_or(i64::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Removal {
    PathChanged,
    Failed(String),
}

fn id_of(stat: &rustix::fs::Stat) -> (u64, u64) {
    #[cfg(target_os = "linux")]
    let device = stat.st_dev;
    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::cast_sign_loss)]
    let device = stat.st_dev as u64;
    (device, stat.st_ino)
}

fn open_dir(at: impl AsFd, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat(at, name, DIR_FLAGS, Mode::empty())
}

fn fstat_is(fd: impl AsFd, id: (u64, u64)) -> bool {
    rustix::fs::fstat(fd).is_ok_and(|s| id_of(&s) == id)
}

fn open_checked(at: impl AsFd, name: &OsStr, id: (u64, u64)) -> Result<OwnedFd, Removal> {
    let fd = open_dir(at, name).map_err(|_| Removal::PathChanged)?;
    if fstat_is(&fd, id) {
        Ok(fd)
    } else {
        Err(Removal::PathChanged)
    }
}

fn remove(row: &Row, ids: &[(u64, u64)], hook: &dyn Fn(Stage, &Path)) -> Result<(), Removal> {
    let (Some(&folder_id), Some(&build_id), Some(last)) =
        (ids.first(), ids.last(), row.parts.last())
    else {
        return Err(Removal::PathChanged);
    };
    if ids.len() != row.parts.len() + 1 {
        return Err(Removal::PathChanged);
    }
    let mut parent = open_checked(CWD, row.folder.as_os_str(), folder_id)?;
    for (part, &id) in row.parts[..row.parts.len() - 1].iter().zip(&ids[1..]) {
        parent = open_checked(&parent, part, id)?;
    }
    let build = open_checked(&parent, last, build_id)?;
    hook(Stage::Opened, &row.path);
    empty(&build, build_id.0, &row.path).map_err(Removal::Failed)?;
    drop(build);
    if !rustix::fs::statat(&parent, *last, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|s| id_of(&s) == build_id)
    {
        return Err(Removal::Failed(
            "its contents were removed, but its name no longer holds it: the empty directory is left".to_string(),
        ));
    }
    rustix::fs::unlinkat(&parent, *last, AtFlags::REMOVEDIR)
        .map_err(|e| Removal::Failed(format!("{}: {e}", row.path.display())))
}

fn empty(dir: &OwnedFd, dev: u64, shown: &Path) -> Result<(), String> {
    let failed = |e: rustix::io::Errno| format!("{}: {e}", shown.display());
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name().to_owned();
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    for name in names {
        let os = OsStr::from_bytes(name.as_bytes());
        let path = shown.join(os);
        if Path::new(os).extension().is_some_and(|e| e == "jsonl") {
            return Err(format!(
                "{} is a transcript: it is never removed",
                path.display()
            ));
        }
        if name.as_bytes() == b".git" {
            return Err(format!(
                "{} is a git repository's: it is never removed",
                path.display()
            ));
        }
        let failed = |e: rustix::io::Errno| format!("{}: {e}", path.display());
        let stat = match rustix::fs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(failed(e)),
        };
        let id = id_of(&stat);
        if id.0 != dev {
            return Err(format!("{} is on another device", path.display()));
        }
        if FileType::from_raw_mode(stat.st_mode).is_dir() {
            let child = open_dir(dir, os).map_err(failed)?;
            if !fstat_is(&child, id) {
                return Err(format!("{} changed while it was removed", path.display()));
            }
            empty(&child, dev, &path)?;
            drop(child);
            rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR).map_err(failed)?;
        } else {
            rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::empty()).map_err(failed)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

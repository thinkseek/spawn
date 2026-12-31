//! Git-mirror side of handoff sealing (Phase 2A): bounded read-only git queries and remote_report.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use sha2::Digest as _;
use spawn_core::coord::{
    Evidence, FileLockLease, HandoffDraft, HandoffPacket, RECORD_CAP, RepoPath, Sha256,
    TaskContract,
};
use spawn_core::id::CommitId;
use spawn_postgres::PostgresStore;

use super::context_pack::{Record, feature_slice};
use super::prompts::HANDOFF;
use super::reports::context_store;
use super::seal::{
    CommitView, Entry, MAX_SEAL_BLOB_BYTES, REGISTRY, RegistryFile, SealRefusal, Sealing, Sources,
    Violation, added, check, check_intent, fits, format_masked_fields, parse_draft_for_seal,
    redact_draft_credentials, seal,
};
use crate::coord_store::cas::ContextCas;

const CHUNK: usize = 64 * 1024;
const LISTING_BYTES_CAP: usize = 64 * 1024;
const DIFF_TREE_BYTES_CAP: usize = 4 * 1024 * 1024;
const STDERR_BYTES_CAP: usize = 16 * 1024;
const POLL: Duration = Duration::from_millis(5);
const PIPE_DRAIN_CAP: Duration = Duration::from_millis(250);
static MERGE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct MergeObjects {
    dir: PathBuf,
    alternate: PathBuf,
}

impl MergeObjects {
    fn beside(mirror: &Path) -> Result<Self, String> {
        let alternate = std::fs::canonicalize(mirror.join("objects"))
            .map_err(|e| format!("the objects of {}: {e}", mirror.display()))?;
        let dir = loop {
            let seq = MERGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("spawn-merge-{}-{seq:x}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("make {}: {e}", dir.display())),
            }
        };
        let made = std::fs::create_dir(dir.join("info")).and_then(|()| {
            let mut line = alternate.clone().into_os_string();
            line.push("\n");
            std::fs::write(dir.join("info").join("alternates"), line.as_encoded_bytes())
        });
        let objects = Self { dir, alternate };
        match made {
            Ok(()) => Ok(objects),
            Err(e) => Err(format!(
                "name {} as the objects of {}: {e}",
                objects.alternate.display(),
                objects.dir.display()
            )),
        }
    }
}

impl Drop for MergeObjects {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Bounded {
    Read(Vec<u8>),
    Over,
}

impl Bounded {
    fn whole(self, what: &str, cap: usize) -> Result<Vec<u8>, String> {
        match self {
            Self::Read(bytes) => Ok(bytes),
            Self::Over => Err(format!("git {what} wrote more than {cap} bytes")),
        }
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn noisy(named: &str) -> String {
    format!("git {named} wrote more than {STDERR_BYTES_CAP} bytes to its standard error")
}

#[derive(Debug)]
enum ReadCap {
    Fit(Vec<u8>),
    Over,
}

fn read_capped(
    mut reader: impl std::io::Read,
    cap: usize,
    over: &AtomicBool,
) -> Result<ReadCap, String> {
    let (mut bytes, mut buf) = (Vec::new(), vec![0u8; CHUNK]);
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(ReadCap::Fit(bytes)),
            Ok(n) if bytes.len() + n > cap => {
                over.store(true, Ordering::Release);
                return Ok(ReadCap::Over);
            }
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read git output: {e}")),
        }
    }
}

struct Drained {
    over: Arc<AtomicBool>,
    pipe: Receiver<Result<ReadCap, String>>,
}

fn drain(reader: impl std::io::Read + Send + 'static, cap: usize) -> Drained {
    let over = Arc::new(AtomicBool::new(false));
    let (send, pipe) = sync_channel(1);
    let flag = Arc::clone(&over);
    std::thread::spawn(move || {
        let _ = send.send(read_capped(reader, cap, &flag));
    });
    Drained { over, pipe }
}

impl Drained {
    fn taken(&self, until: Instant) -> Option<Result<ReadCap, String>> {
        self.pipe
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .ok()
    }
}

#[derive(Debug)]
enum Ended {
    Status(std::process::ExitStatus),
    Over,
}

#[derive(Debug)]
pub(super) struct Run {
    ended: Ended,
    out: Vec<u8>,
    err: Vec<u8>,
}

impl Run {
    fn said(&self) -> String {
        String::from_utf8_lossy(&self.err).trim().to_string()
    }

    #[cfg(test)]
    pub(super) fn read(&self) -> (bool, &[u8]) {
        (
            matches!(self.ended, Ended::Status(s) if s.success()),
            &self.out,
        )
    }
}

fn waited(
    child: &mut Child,
    named: &str,
    deadline: Instant,
    over: Option<&AtomicBool>,
    said: Option<&AtomicBool>,
) -> Result<Ended, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Ended::Status(status)),
            Ok(None) => {}
            Err(e) => {
                stop(child);
                return Err(format!("wait for git {named}: {e}"));
            }
        }
        if said.is_some_and(|f| f.load(Ordering::Acquire)) {
            stop(child);
            return Err(noisy(named));
        }
        if over.is_some_and(|f| f.load(Ordering::Acquire)) {
            stop(child);
            return Ok(Ended::Over);
        }
        if Instant::now() >= deadline {
            stop(child);
            return Err(format!("git {named} ran past its deadline"));
        }
        std::thread::sleep(POLL);
    }
}

pub(super) fn piped(
    mut child: Child,
    named: &str,
    cap: usize,
    deadline: Instant,
) -> Result<Run, String> {
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        stop(&mut child);
        return Err(format!("git {named} gave no output"));
    };
    let (out, err) = (drain(stdout, cap), drain(stderr, STDERR_BYTES_CAP));
    let ended = waited(
        &mut child,
        named,
        deadline,
        Some(&out.over),
        Some(&err.over),
    )?;
    let until = Instant::now()
        .checked_add(PIPE_DRAIN_CAP)
        .map_or(deadline, |s| s.min(deadline));
    let Some(read) = out.taken(until) else {
        return Err(format!(
            "git {named} left its output held open past its deadline"
        ));
    };
    let over = matches!(ended, Ended::Over) || matches!(read, Ok(ReadCap::Over));
    let read = match read {
        Ok(ReadCap::Fit(bytes)) => bytes,
        Ok(ReadCap::Over) => Vec::new(),
        Err(_) if over => Vec::new(),
        Err(why) => return Err(format!("git {named}: {why}")),
    };
    let said = match err.taken(until) {
        Some(Ok(ReadCap::Over)) => return Err(noisy(named)),
        Some(Ok(ReadCap::Fit(bytes))) => bytes,
        Some(Err(_)) | None if over => Vec::new(),
        Some(Err(why)) => return Err(format!("git {named} stderr: {why}")),
        None => {
            return Err(format!(
                "git {named} left its stderr held open past its deadline"
            ));
        }
    };
    Ok(Run {
        ended: if over { Ended::Over } else { ended },
        out: read,
        err: said,
    })
}

fn git_for<'a>(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    arguments: &[&'a str],
    deadline: Instant,
) -> Result<(&'a str, Command), String> {
    let named = arguments.first().copied().unwrap_or_default();
    if Instant::now() >= deadline {
        return Err(format!(
            "git {named} in {} is not started: its deadline has passed",
            mirror.display()
        ));
    }
    let mut cmd = crate::sources::controller_git();
    cmd.arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(mirror)
        .args(arguments);
    if let Some(obj) = objects {
        cmd.env("GIT_OBJECT_DIRECTORY", &obj.dir)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &obj.alternate);
    }
    Ok((named, cmd))
}

fn git_run(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    arguments: &[&str],
    ask: Option<&[u8]>,
    cap: usize,
    deadline: Instant,
) -> Result<Run, String> {
    let (named, mut cmd) = git_for(mirror, objects, arguments, deadline)?;
    if ask.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run git: {e}"))?;
    if let Some(ask) = ask {
        let Some(mut input) = child.stdin.take() else {
            stop(&mut child);
            return Err(format!("git {named} in {} took no input", mirror.display()));
        };
        let asked = input.write_all(ask);
        drop(input);
        if let Err(e) = asked {
            stop(&mut child);
            return Err(format!("ask git {named} in {}: {e}", mirror.display()));
        }
    }
    piped(child, named, cap, deadline).map_err(|why| format!("{why} in {}", mirror.display()))
}

fn git_bytes(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    arguments: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<Bounded, String> {
    let named = arguments.first().copied().unwrap_or_default();
    let run = git_run(mirror, objects, arguments, None, cap, deadline)?;
    match run.ended {
        Ended::Over => Ok(Bounded::Over),
        Ended::Status(s) if s.success() => Ok(Bounded::Read(run.out)),
        Ended::Status(_) => Err(format!(
            "git {named} in {}: {}",
            mirror.display(),
            run.said()
        )),
    }
}

pub(super) fn holds_commit(mirror: &Path, commit: &str, deadline: Instant) -> Result<bool, String> {
    let ask = format!("{commit}\n");
    let run = git_run(
        mirror,
        None,
        &["cat-file", "--batch-check=%(objecttype)"],
        Some(ask.as_bytes()),
        LISTING_BYTES_CAP,
        deadline,
    )?;
    let said = String::from_utf8_lossy(&run.out).trim().to_string();
    let asked = "cat-file --batch-check";
    match run.ended {
        Ended::Status(s) if s.success() => match said.as_str() {
            "commit" => Ok(true),
            "blob" | "tree" | "tag" => Ok(false),
            _ if said.strip_prefix(commit).is_some_and(|r| r == " missing") => Ok(false),
            other => Err(format!(
                "git {asked} {commit} in {} said {other:?}",
                mirror.display()
            )),
        },
        Ended::Status(s) => Err(format!(
            "git {asked} {commit} in {} ended {s}: {}",
            mirror.display(),
            run.said()
        )),
        Ended::Over => Err(format!(
            "git {asked} {commit} in {} wrote more than {LISTING_BYTES_CAP} bytes",
            mirror.display()
        )),
    }
}

pub(super) fn is_ancestor(
    mirror: &Path,
    ancestor: &str,
    descendant: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let run = git_run(
        mirror,
        None,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        None,
        LISTING_BYTES_CAP,
        deadline,
    )?;
    match run.ended {
        Ended::Status(s) if s.success() => Ok(true),
        Ended::Status(s) if s.code() == Some(1) => Ok(false),
        Ended::Status(s) => Err(format!(
            "git merge-base --is-ancestor {ancestor} {descendant} in {} ended {s}: {}",
            mirror.display(),
            run.said()
        )),
        Ended::Over => Err(format!(
            "git merge-base --is-ancestor in {} wrote anything at all",
            mirror.display()
        )),
    }
}

fn is_object_name(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn merge_base(mirror: &Path, a: &str, b: &str, deadline: Instant) -> Result<String, String> {
    let found = git_bytes(
        mirror,
        None,
        &["merge-base", a, b],
        LISTING_BYTES_CAP,
        deadline,
    )?
    .whole("merge-base", LISTING_BYTES_CAP)?;
    let commit = String::from_utf8_lossy(&found).trim().to_string();
    if is_object_name(&commit) {
        Ok(commit)
    } else {
        Err(format!("git merge-base of {a} and {b} said {commit:?}"))
    }
}

fn stream_blob(
    mirror: &Path,
    oid: &str,
    cap: usize,
    deadline: Instant,
    mut sink: impl FnMut(&[u8]),
) -> Result<usize, String> {
    if Instant::now() >= deadline {
        return Err(format!(
            "git cat-file blob {oid} is not started: its deadline has passed"
        ));
    }
    let mut child = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(mirror)
        .args(["cat-file", "blob", oid])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("run git: {e}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        stop(&mut child);
        return Err(format!("git cat-file blob {oid} gave no output"));
    };
    let (send, recv) = sync_channel::<Result<Vec<u8>, String>>(2);
    let blob = oid.to_string();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => return,
                Ok(n) if send.send(Ok(buf[..n].to_vec())).is_err() => return,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let _ = send.send(Err(format!("read git cat-file blob {blob}: {e}")));
                    return;
                }
            }
        }
    });
    let mut total = 0usize;
    let streamed = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(format!("git cat-file blob {oid} ran past its deadline"));
        }
        match recv.recv_timeout(left) {
            Ok(Ok(chunk)) => {
                total += chunk.len();
                if total > cap {
                    break Err(format!("blob {oid} is over {cap} bytes"));
                }
                sink(&chunk);
            }
            Ok(Err(why)) => break Err(why),
            Err(RecvTimeoutError::Timeout) => {
                break Err(format!("git cat-file blob {oid} ran past its deadline"));
            }
            Err(RecvTimeoutError::Disconnected) => break Ok(total),
        }
    };
    drop(recv);
    let total = match streamed {
        Ok(t) => t,
        Err(why) => {
            stop(&mut child);
            return Err(why);
        }
    };
    match waited(
        &mut child,
        &format!("cat-file blob {oid}"),
        deadline,
        None,
        None,
    )? {
        Ended::Status(s) if s.success() => Ok(total),
        Ended::Status(s) => Err(format!(
            "git cat-file blob {oid} in {}: {s}",
            mirror.display()
        )),
        Ended::Over => Err(format!(
            "git cat-file blob {oid} in {} wrote past its cap",
            mirror.display()
        )),
    }
}

fn read_blob(mirror: &Path, oid: &str, cap: usize, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    stream_blob(mirror, oid, cap, deadline, |c| bytes.extend_from_slice(c))?;
    Ok(bytes)
}

fn hash_blob(mirror: &Path, oid: &str, cap: usize, deadline: Instant) -> Result<Sha256, String> {
    let mut hasher = sha2::Sha256::new();
    stream_blob(mirror, oid, cap, deadline, |c| hasher.update(c))?;
    format!(
        "sha256:{}",
        spawn_core::node_proto::codec::hex(&hasher.finalize())
    )
    .parse()
    .map_err(|e| format!("the sha256 of blob {oid}: {e}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Listed {
    mode: String,
    oid: String,
    size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    File { oid: String, size: u64 },
    Symlink,
    Gitlink,
    Directory,
    ThroughSymlink,
}

impl Found {
    const fn kind(&self) -> &'static str {
        match self {
            Self::File { .. } => "a regular file",
            Self::Symlink => "a symlink",
            Self::Gitlink => "a gitlink",
            Self::Directory => "a directory",
            Self::ThroughSymlink => "reached through a symlink",
        }
    }

    const fn is_leaf(&self) -> bool {
        matches!(self, Self::File { .. } | Self::Symlink | Self::Gitlink)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ContextAccess<'a> {
    Open(&'a ContextCas),
    Unopened(&'a str),
    Absent,
}

impl std::fmt::Debug for ContextAccess<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open(_) => out.write_str("Open(the context store)"),
            Self::Unopened(why) => write!(out, "Unopened({why:?})"),
            Self::Absent => out.write_str("Absent"),
        }
    }
}

pub(crate) struct GitTree<'a> {
    mirror: &'a Path,
    commit: String,
    cas: ContextAccess<'a>,
    deadline: Instant,
    blobs: RefCell<BTreeMap<Sha256, (String, u64)>>,
}

impl<'a> GitTree<'a> {
    pub(crate) fn new(
        mirror: &'a Path,
        commit: &str,
        cas: ContextAccess<'a>,
        deadline: Instant,
    ) -> Self {
        Self {
            mirror,
            commit: commit.to_string(),
            cas,
            deadline,
            blobs: RefCell::new(BTreeMap::new()),
        }
    }

    fn listed(&self, path: &str) -> Result<Option<Listed>, String> {
        let listed = git_bytes(
            self.mirror,
            None,
            &["ls-tree", "-l", "-z", &self.commit, "--", path],
            LISTING_BYTES_CAP,
            self.deadline,
        )?
        .whole("ls-tree", LISTING_BYTES_CAP)?;
        for line in listed.split(|b| *b == 0).filter(|l| !l.is_empty()) {
            let line = std::str::from_utf8(line)
                .map_err(|_| format!("`{path}` is listed in {} as no UTF-8", self.commit))?;
            let Some((meta, name)) = line.split_once('\t') else {
                return Err(format!("git ls-tree said {line:?}"));
            };
            if name != path {
                continue;
            }
            let mut f = meta.split_whitespace();
            let (Some(mode), Some(_), Some(oid), Some(size)) =
                (f.next(), f.next(), f.next(), f.next())
            else {
                return Err(format!("git ls-tree said {line:?}"));
            };
            let size = match size {
                "-" => None,
                s => Some(
                    s.parse::<u64>()
                        .map_err(|_| format!("git ls-tree said {line:?}"))?,
                ),
            };
            return Ok(Some(Listed {
                mode: mode.to_string(),
                oid: oid.to_string(),
                size,
            }));
        }
        Ok(None)
    }

    fn find(&self, path: &RepoPath) -> Result<Option<Found>, String> {
        let mut names = path.as_str().split('/').peekable();
        let mut prefix = String::new();
        while let Some(name) = names.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(name);
            let last = names.peek().is_none();
            let Some(listed) = self.listed(&prefix)? else {
                return Ok(None);
            };
            match (listed.mode.as_str(), last) {
                ("100644" | "100755", true) => {
                    let size = listed
                        .size
                        .ok_or_else(|| format!("`{prefix}` is listed with no size"))?;
                    return Ok(Some(Found::File {
                        oid: listed.oid,
                        size,
                    }));
                }
                ("040000", true) => return Ok(Some(Found::Directory)),
                ("120000", true) => return Ok(Some(Found::Symlink)),
                ("160000", true) => return Ok(Some(Found::Gitlink)),
                ("040000", false) => {}
                ("120000", false) => return Ok(Some(Found::ThroughSymlink)),
                ("100644" | "100755" | "160000", false) => return Ok(None),
                (other, _) => return Err(format!("`{prefix}` has the mode {other}")),
            }
        }
        Ok(None)
    }

    fn bytes_of(&self, digest: &Sha256) -> Result<Vec<u8>, String> {
        let (oid, _) = self
            .blobs
            .borrow()
            .get(digest)
            .cloned()
            .ok_or_else(|| format!("{digest} was not read from {}", self.commit))?;
        read_blob(self.mirror, &oid, MAX_SEAL_BLOB_BYTES, self.deadline)
    }

    pub(crate) fn read_file(&self, path: &RepoPath) -> Result<Option<Vec<u8>>, String> {
        match self.find(path)? {
            Some(Found::File { oid, size }) if fits(size, MAX_SEAL_BLOB_BYTES) => {
                read_blob(self.mirror, &oid, MAX_SEAL_BLOB_BYTES, self.deadline).map(Some)
            }
            Some(Found::File { size, .. }) => Err(format!(
                "`{path}` is {size} bytes, over {MAX_SEAL_BLOB_BYTES}"
            )),
            Some(other) => Err(format!("`{path}` is {}", other.kind())),
            None => Ok(None),
        }
    }
}

impl CommitView for GitTree<'_> {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        Ok(match self.find(path)? {
            None => None,
            Some(Found::File { size, .. }) if !fits(size, MAX_SEAL_BLOB_BYTES) => {
                Some(Entry::Oversized(size))
            }
            Some(Found::File { oid, size }) => {
                let digest = hash_blob(self.mirror, &oid, MAX_SEAL_BLOB_BYTES, self.deadline)?;
                self.blobs.borrow_mut().insert(digest, (oid, size));
                Some(Entry::Blob(digest))
            }
            Some(Found::Symlink) => Some(Entry::Symlink),
            Some(Found::Gitlink) => Some(Entry::Gitlink),
            Some(Found::Directory) => Some(Entry::Directory),
            Some(Found::ThroughSymlink) => Some(Entry::ThroughSymlink),
        })
    }

    fn is_leaf(&self, path: &RepoPath) -> Result<bool, String> {
        Ok(self.find(path)?.as_ref().is_some_and(Found::is_leaf))
    }

    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String> {
        Ok(self.blobs.borrow().contains_key(digest))
    }
}

impl Sources for GitTree<'_> {
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        match self.cas {
            ContextAccess::Open(cas) => cas.get(digest),
            ContextAccess::Absent => Ok(None),
            ContextAccess::Unopened(why) => Err(format!("open the context store: {why}")),
        }
    }

    fn registry(&self) -> Result<RegistryFile, String> {
        let path = RepoPath::new(REGISTRY).map_err(|e| e.to_string())?;
        let commit = &self.commit;
        Ok(match self.find(&path)? {
            Some(Found::File { oid, size }) if fits(size, MAX_SEAL_BLOB_BYTES) => {
                RegistryFile::Bytes(read_blob(
                    self.mirror,
                    &oid,
                    MAX_SEAL_BLOB_BYTES,
                    self.deadline,
                )?)
            }
            Some(Found::File { size, .. }) => RegistryFile::Unreadable(format!(
                "`{REGISTRY}` is {size} bytes in the commit {commit}, over the {MAX_SEAL_BLOB_BYTES} a seal reads"
            )),
            Some(other) => RegistryFile::Unreadable(format!(
                "`{REGISTRY}` is {} in the commit {commit}, not a file",
                other.kind()
            )),
            None => RegistryFile::Unreadable(format!("the commit {commit} holds no `{REGISTRY}`")),
        })
    }
}

#[derive(Debug)]
pub(super) struct Changes {
    pub(super) touched: BTreeSet<RepoPath>,
    pub(super) added: BTreeSet<RepoPath>,
}

fn measured_from(
    mirror: &Path,
    from: &str,
    turn: &GitTree<'_>,
    cas: ContextAccess<'_>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let touched = match touched(
        mirror,
        None,
        from,
        &turn.commit,
        DIFF_TREE_BYTES_CAP,
        deadline,
    )? {
        Ok(t) => t,
        Err(why) => return Ok(Err(why)),
    };
    let before = GitTree::new(mirror, from, cas, deadline);
    let added_paths = added(&touched, turn, &before)?;
    Ok(Ok(Changes {
        touched,
        added: added_paths,
    }))
}

fn merge_tree(
    mirror: &Path,
    objects: &MergeObjects,
    contract_base: &str,
    main_mb: &str,
    deadline: Instant,
) -> Result<(String, BTreeSet<RepoPath>), String> {
    let named = format!(
        "merge-tree of {contract_base} and {main_mb} in {}",
        mirror.display()
    );
    let run = git_run(
        mirror,
        Some(objects),
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            contract_base,
            main_mb,
        ],
        None,
        DIFF_TREE_BYTES_CAP,
        deadline,
    )?;
    let clean = match run.ended {
        Ended::Status(s) if s.success() => true,
        Ended::Status(s) if s.code() == Some(1) => false,
        Ended::Status(s) => return Err(format!("git {named} ended {s}: {}", run.said())),
        Ended::Over => {
            return Err(format!(
                "git {named} wrote more than {DIFF_TREE_BYTES_CAP} bytes"
            ));
        }
    };
    let mut parts = run.out.split(|b| *b == 0);
    let tree = parts
        .next()
        .map(|p| String::from_utf8_lossy(p).trim().to_string())
        .unwrap_or_default();
    if !is_object_name(&tree) {
        return Err(format!("git {named} said {tree:?}"));
    }
    let mut conflicted = BTreeSet::new();
    if !clean {
        for part in parts.take_while(|p| !p.is_empty()) {
            let text = std::str::from_utf8(part)
                .map_err(|_| format!("git {named} named a path that is not UTF-8"))?;
            if text != HANDOFF {
                conflicted.insert(
                    RepoPath::new(text).map_err(|e| format!("git {named} named `{text}`: {e}"))?,
                );
            }
        }
    }
    Ok((tree, conflicted))
}

pub(super) fn changes(
    mirror: &Path,
    contract_base: &str,
    turn: &GitTree<'_>,
    cas: ContextAccess<'_>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let head = turn.commit.as_str();
    let main_mb = merge_base(mirror, "refs/heads/main", head, deadline)?;
    if !holds_commit(mirror, contract_base, deadline)? {
        return Err(format!(
            "mirror {} does not hold contract base {contract_base}",
            mirror.display()
        ));
    }
    let built_on = is_ancestor(mirror, contract_base, head, deadline)?;
    if !built_on || is_ancestor(mirror, &main_mb, contract_base, deadline)? {
        let from = if built_on {
            contract_base
        } else {
            main_mb.as_str()
        };
        return measured_from(mirror, from, turn, cas, deadline);
    }
    if is_ancestor(mirror, contract_base, &main_mb, deadline)? {
        return measured_from(mirror, &main_mb, turn, cas, deadline);
    }
    let objects = MergeObjects::beside(mirror)?;
    let (tree, conflicted) = merge_tree(mirror, &objects, contract_base, &main_mb, deadline)?;
    let mut touched = match touched(
        mirror,
        Some(&objects),
        &tree,
        head,
        DIFF_TREE_BYTES_CAP,
        deadline,
    )? {
        Ok(p) => p,
        Err(why) => return Ok(Err(why)),
    };
    touched.extend(conflicted);
    let branch_added = added(
        &touched,
        turn,
        &GitTree::new(mirror, contract_base, cas, deadline),
    )?;
    let main_added = added(
        &touched,
        turn,
        &GitTree::new(mirror, &main_mb, cas, deadline),
    )?;
    let both_added = branch_added.intersection(&main_added).cloned().collect();
    Ok(Ok(Changes {
        touched,
        added: both_added,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteReport {
    Prose,
    Sealed(HandoffPacket),
    Refused(RemoteRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteRefusal {
    DraftOnly { detail: String },
    WorkInvalid { detail: String },
}

impl RemoteRefusal {
    pub(crate) fn detail(&self) -> &str {
        match self {
            Self::DraftOnly { detail } | Self::WorkInvalid { detail } => detail,
        }
    }
}

pub(crate) fn remote_report(
    store: &PostgresStore,
    root: &Path,
    mirror: &Path,
    task: i64,
    base: Option<&str>,
    head: &str,
    deadline: Instant,
) -> Result<RemoteReport, String> {
    let work_invalid =
        |detail: String| RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail });
    let draft_only = |detail: String| RemoteReport::Refused(RemoteRefusal::DraftOnly { detail });
    let Some(contracted) = store
        .task_contract_held(task)
        .map_err(|e| format!("task {task}'s contract: {e}"))?
    else {
        return Ok(RemoteReport::Prose);
    };
    let Some(base) = base else {
        return Err(format!(
            "task {task}'s delivery base is not known: its handoff is told from that base's"
        ));
    };
    if head == base {
        return Ok(work_invalid(format!(
            "the returned commit {head} is its delivery's base {base}: this delivery made no \
             new commit. Rewrite `{HANDOFF}` afresh with this delivery's work (and commit any \
             code changes), then run `git add -f {HANDOFF}` and `git commit`, push the new \
             commit, and return that new commit hash; a contracted task commits a new \
             `{HANDOFF}` with its work for each delivery"
        )));
    }
    let opened = context_store(root);
    let cas = match &opened {
        Ok(c) => ContextAccess::Open(c),
        Err(why) => ContextAccess::Unopened(why.as_str()),
    };
    let _hold =
        crate::sources::hold_safe_mirror_within(mirror, deadline).map_err(|e| e.to_string())?;
    if !is_ancestor(mirror, base, head, deadline)? {
        return Ok(work_invalid(format!(
            "the returned commit {head} does not descend from its delivery's base {base}: \
             an unchanged conflicted return commits no resolution"
        )));
    }
    let turn = GitTree::new(mirror, head, cas, deadline);
    let changed = match changes(
        mirror,
        contracted.contract.base.commit.as_str(),
        &turn,
        cas,
        deadline,
    )? {
        Ok(c) => c,
        Err(why) => return Ok(work_invalid(why)),
    };
    let violations = check(
        &contracted.contract,
        &changed.touched,
        &changed.added,
        &turn,
    )?;
    if !violations.is_empty() {
        return Ok(work_invalid(
            violations
                .iter()
                .map(Violation::describe)
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    let delivered = GitTree::new(mirror, base, ContextAccess::Absent, deadline);
    let draft = match fresh_draft(&turn, &delivered)? {
        Ok(d) => d,
        Err(why) => return Ok(draft_only(why)),
    };
    let sealing = Sealing {
        task,
        contract: contracted.digest,
        commit: CommitId::new(head).map_err(|e| e.to_string())?,
        touched: changed.touched,
    };
    let packet = match seal_redacted_draft(draft, &contracted.contract, sealing, &turn)? {
        Ok(p) => p,
        Err(refusal) => return Ok(RemoteReport::Refused(refusal)),
    };
    if let ContextAccess::Open(cas) = cas
        && let Err(e) = keep_sealed(cas, task, &packet, &turn)
    {
        eprintln!("integrate: task {task}: its sealed handoff is not in the context store: {e}");
    }
    Ok(RemoteReport::Sealed(packet))
}

fn seal_redacted_draft(
    mut draft: HandoffDraft,
    contract: &TaskContract,
    sealing: Sealing,
    turn: &GitTree<'_>,
) -> Result<Result<HandoffPacket, RemoteRefusal>, String> {
    let task = sealing.task;
    let masked = redact_draft_credentials(&mut draft);
    let (packet, _) = match seal(draft, sealing, turn) {
        Ok(s) => s,
        Err(SealRefusal::Store(e)) => return Err(e),
        Err(r @ (SealRefusal::StaleContract { .. } | SealRefusal::Forged { .. })) => {
            return Ok(Err(RemoteRefusal::WorkInvalid {
                detail: r.describe(),
            }));
        }
        Err(r) => {
            return Ok(Err(RemoteRefusal::DraftOnly {
                detail: r.describe(),
            }));
        }
    };
    if !masked.is_empty() {
        eprintln!(
            "integrate: task {task}: masked credential-shaped text in handoff draft before sealing: {}",
            format_masked_fields(&masked)
        );
    }
    let intent_violations = check_intent(contract, &packet);
    if !intent_violations.is_empty() {
        return Ok(Err(RemoteRefusal::WorkInvalid {
            detail: intent_violations
                .iter()
                .map(Violation::describe)
                .collect::<Vec<_>>()
                .join("; "),
        }));
    }
    if let Err(e) = spawn_postgres::credential_free("handoff", &packet) {
        return Ok(Err(RemoteRefusal::DraftOnly {
            detail: e.to_string(),
        }));
    }
    Ok(Ok(packet))
}

pub(super) fn fresh_draft(
    turn: &GitTree<'_>,
    delivered: &GitTree<'_>,
) -> Result<Result<HandoffDraft, String>, String> {
    let (head, base) = (&turn.commit, &delivered.commit);
    let path = RepoPath::new(HANDOFF).map_err(|e| e.to_string())?;
    let (oid, bytes) = match turn.find(&path)? {
        Some(Found::File { oid, size }) if fits(size, RECORD_CAP) => (
            oid.clone(),
            read_blob(turn.mirror, &oid, RECORD_CAP, turn.deadline)?,
        ),
        Some(Found::File { size, .. }) => {
            return Ok(Err(format!(
                "`{HANDOFF}` is {size} bytes in the returned commit {head}, over the {RECORD_CAP} a draft may hold"
            )));
        }
        None => {
            return Ok(Err(format!(
                "the returned commit {head} holds no `{HANDOFF}`: a contracted task's report is \
                 its handoff, committed with its work"
            )));
        }
        Some(other) => {
            return Ok(Err(format!(
                "`{HANDOFF}` is {} in the returned commit {head}, not a file",
                other.kind()
            )));
        }
    };
    if matches!(delivered.find(&path)?, Some(Found::File { oid: prior, .. }) if prior == oid) {
        return Ok(Err(format!(
            "`{HANDOFF}` in the returned commit {head} is byte-identical to the one its \
             delivery's base {base} holds: the new commit did not update the handoff for this \
             delivery. Rewrite `{HANDOFF}` afresh with this delivery's work, run \
             `git add -f {HANDOFF}` and `git commit` (a follow-up commit is fine), push it, \
             and return the new commit; a contracted task writes its handoff afresh for each \
             delivery"
        )));
    }
    Ok(parse_draft_for_seal(&bytes).map_err(|r| r.describe()))
}

pub(super) fn touched(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    from: &str,
    head: &str,
    cap: usize,
    deadline: Instant,
) -> Result<Result<BTreeSet<RepoPath>, String>, String> {
    let Bounded::Read(changed) = git_bytes(
        mirror,
        objects,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            from,
            head,
        ],
        cap,
        deadline,
    )?
    else {
        return Ok(Err(format!(
            "the returned commit {head} changes more paths than the {cap} bytes of names a turn may hand back"
        )));
    };
    let mut out = BTreeSet::new();
    for name in changed.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let Ok(text) = std::str::from_utf8(name) else {
            return Ok(Err(format!(
                "the returned commit {head} changes a path that is not UTF-8"
            )));
        };
        if text == HANDOFF {
            continue;
        }
        match RepoPath::new(text) {
            Ok(p) => {
                out.insert(p);
            }
            Err(e) => {
                return Ok(Err(format!(
                    "the returned commit {head} changes `{text}`: {e}"
                )));
            }
        }
    }
    Ok(Ok(out))
}

fn keep_sealed(
    cas: &ContextCas,
    task: i64,
    packet: &HandoffPacket,
    turn: &GitTree<'_>,
) -> Result<(), String> {
    let mut pinned = vec![cas.put(packet)?];
    let cited = packet
        .artifacts
        .iter()
        .map(|a| a.blob)
        .chain(packet.facts.iter().filter_map(|f| match &f.evidence {
            Evidence::Blob { blob, .. } => Some(*blob),
            Evidence::Test { .. } | Evidence::Check { .. } => None,
        }));
    for blob in cited {
        pinned.push(cas.put_bytes(&turn.bytes_of(&blob)?)?);
    }
    cas.pin_task(task, &pinned)
}

pub(crate) fn feature_slice_at(
    mirror: &Path,
    commit: &str,
    leases: &BTreeSet<FileLockLease>,
    deadline: Instant,
) -> Option<Record> {
    let _hold = crate::sources::hold_safe_mirror_within(mirror, deadline).ok()?;
    let path = RepoPath::new(REGISTRY).ok()?;
    let registry = GitTree::new(mirror, commit, ContextAccess::Absent, deadline)
        .read_file(&path)
        .ok()??;
    feature_slice(&registry, leases)
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*; use std::os::unix::fs::PermissionsExt as _;
    #[test]
    fn merge_objects_temp_dir_is_private() {
        let sc = crate::test_scratch::TestScratch::new("seal-git", "merge-mode"); let mirror = sc.path().join("mirror");
        std::fs::create_dir_all(mirror.join("objects")).unwrap(); let objects = MergeObjects::beside(&mirror).unwrap();
        assert_eq!(std::fs::symlink_metadata(&objects.dir).unwrap().permissions().mode() & 0o777, 0o700);
    }
}

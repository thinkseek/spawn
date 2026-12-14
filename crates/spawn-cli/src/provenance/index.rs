//! Git provenance walker (`spawn prov index`): walks `main` first-parents and `spawn/*` branches,
//! recording `edit`/`land`/`import` Changes, entries, `includes`/`supersedes` edges, and D6 oversized files.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use serde_json::json;
use sha2::{Digest, Sha256};
use spawn_cas::{
    CAS_MARKER, CommitActor, CommitObject, CommitOrigin, CommitV2, Digest as CasDigest,
    Store as CasStore, WorkBoundary, WorkChange, empty_tree_digest,
};
use spawn_postgres::PostgresStore;
use spawn_postgres::provenance::{
    ProvAttributionSource, ProvBoundary, ProvChangeInput, ProvChangeKind, ProvChangeRecord,
    ProvEdgeInput, ProvEdgeKind, ProvEntryClass, ProvEntryInput, ProvTaskFacts,
};

pub(crate) const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
pub(crate) const FOLD_OVER: usize = 10_000;
const GENERATED_FILES: [&str; 1] = ["docs/feature-map/registry.json"];
pub(crate) const UNKNOWN_AGENT: &str = "unknown";
pub(crate) const IMPORTED_AGENT: &str = "imported";
pub(crate) const MAIN: &str = "refs/heads/main";
pub(crate) const BRANCHES: &str = "refs/heads/spawn/";

pub(crate) const REASON_DEFECT: &str = "defect";
pub(crate) const EVIDENCE_LEVEL1: &str = "level1_revert";
pub(crate) const EVIDENCE_LEVEL2: &str = "level2_bisect";
pub(crate) const EVIDENCE_UNVERIFIED: &str = "unverified_revert";
pub(crate) const EVIDENCE_FIXES: &str = "dispatcher_fixes";
pub(crate) const EVIDENCE_SUPERSEDES: &str = "dispatcher_supersedes";

pub(crate) fn change_id(domain: &str, key: &str) -> String {
    let mut hash = Sha256::new();
    for part in [
        b"spawn-change-v1".as_slice(),
        &[0],
        domain.as_bytes(),
        &[0],
        key.as_bytes(),
    ] {
        hash.update(part);
    }
    format!("c{}", &base32(&hash.finalize())[..26])
}

pub(crate) fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let (mut out, mut buffer, mut bits) =
        (String::with_capacity(bytes.len().div_ceil(5) * 8), 0u32, 0);
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((buffer >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buffer << (5 - bits)) & 31) as usize]));
    }
    out
}

pub(crate) fn domain_of(source: &str) -> String {
    format!("git:{source}")
}
pub(crate) fn edit_task_key(task: i64) -> String {
    format!("edit:task:{task}")
}
pub(crate) fn edit_branch_key(branch: &str, merge_base: &str) -> String {
    format!("edit:branch:{branch}:{merge_base}")
}
pub(crate) fn land_key(task: i64, head: &str) -> String {
    format!("land:{task}:{head}")
}
pub(crate) fn import_key(commit: &str) -> String {
    format!("import:{commit}")
}
pub(crate) fn git1(oid: &str) -> String {
    format!("git1:{oid}")
}

pub(crate) fn stored_path(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes)
        && !text.starts_with('"')
        && !text.chars().any(char::is_control)
    {
        return text.to_string();
    }
    let (mut out, mut rest) = (String::from("\""), bytes);
    while !rest.is_empty() {
        let (good, bad) = match std::str::from_utf8(rest) {
            Ok(t) => (t, &[][..]),
            Err(e) => {
                let (g, b) = rest.split_at(e.valid_up_to());
                (std::str::from_utf8(g).unwrap_or_default(), b)
            }
        };
        for c in good.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                c if c.is_control() && u32::from(c) < 0x100 => {
                    let _ = write!(out, "\\{:03o}", u32::from(c));
                }
                other => out.push(other),
            }
        }
        match bad.split_first() {
            Some((byte, after)) => {
                let _ = write!(out, "\\{byte:03o}");
                rest = after;
            }
            None => rest = &[],
        }
    }
    out.push('"');
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    pub(crate) execution: Option<String>,
}

pub(crate) fn checkpoint_execution(message: &str) -> Option<Checkpoint> {
    let subject = message.lines().next().unwrap_or_default().trim_end();
    if subject == "spawn checkpoint" {
        return Some(Checkpoint { execution: None });
    }
    let execution = subject
        .strip_prefix("spawn checkpoint ")?
        .split_whitespace()
        .next()?;
    Some(Checkpoint {
        execution: Some(execution.to_string()),
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Trailers {
    pub(crate) task: Option<i64>,
    pub(crate) head: Option<String>,
}

pub(crate) fn trailers(message: &str) -> Trailers {
    let text = message.trim_end();
    let last = text.rsplit("\n\n").next().unwrap_or_default();
    if last.len() == text.len() {
        return Trailers::default();
    }
    let mut found = Trailers::default();
    for line in last.lines() {
        if let Some(task) = line.strip_prefix("Spawn-Task: ") {
            found.task = task.trim().parse().ok();
        } else if let Some(head) = line.strip_prefix("Spawn-Head: ") {
            let h = head.trim();
            if h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                found.head = Some(h.to_ascii_lowercase());
            }
        }
    }
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DirectiveKind {
    Reverts,
    Fixes,
    Supersedes(SupersedeReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SupersedeReason {
    Refactor,
    Format,
    Planned,
    Requirement,
}

impl SupersedeReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Refactor => "refactor",
            Self::Format => "format",
            Self::Planned => "planned",
            Self::Requirement => "requirement",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        Some(match word.to_ascii_lowercase().as_str() {
            "refactor" => Self::Refactor,
            "format" => Self::Format,
            "planned" => Self::Planned,
            "requirement" => Self::Requirement,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Directive {
    pub(crate) kind: DirectiveKind,
    pub(crate) task: i64,
}

pub(crate) fn directives(brief: &str) -> Vec<Directive> {
    let mut found = Vec::new();
    for d in brief.lines().filter_map(directive) {
        if !found.contains(&d) {
            found.push(d);
        }
    }
    found
}

fn directive(line: &str) -> Option<Directive> {
    let mut text = line.trim();
    if let Some(rest) = text.strip_prefix(['-', '*'])
        && rest.starts_with(char::is_whitespace)
    {
        text = rest.trim_start();
    }
    let text = text.strip_suffix('.').unwrap_or(text).trim_end();
    let (word, rest) = text.split_once(':')?;
    let word = word.trim().to_ascii_lowercase();
    let rest = rest.trim_start();
    if !rest.get(..4)?.eq_ignore_ascii_case("task") {
        return None;
    }
    let rest = rest[4..].trim_start();
    let rest = rest.strip_prefix('#').unwrap_or(rest);
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || (digits < rest.len() && !rest[digits..].starts_with([' ', '\t', '('])) {
        return None;
    }
    let task: i64 = rest[..digits].parse().ok().filter(|t| *t > 0)?;
    let tail = rest[digits..].trim();
    let kind = match word.as_str() {
        "reverts" if tail.is_empty() => DirectiveKind::Reverts,
        "fixes" if tail.is_empty() => DirectiveKind::Fixes,
        "supersedes" => DirectiveKind::Supersedes(SupersedeReason::parse(
            tail.strip_prefix('(')?.strip_suffix(')')?.trim(),
        )?),
        _ => return None,
    };
    Some(Directive { kind, task })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawDiff {
    pub(crate) path: Vec<u8>,
    pub(crate) old_mode: String,
    pub(crate) new_mode: String,
    pub(crate) old: Option<String>,
    pub(crate) new: Option<String>,
}

pub(crate) fn parse_raw(listing: &[u8]) -> Result<Vec<RawDiff>, String> {
    let (mut fields, mut diffs) = (listing.split(|&b| b == 0), Vec::new());
    while let Some(header) = fields.next() {
        if header.is_empty() {
            continue;
        }
        let header = std::str::from_utf8(header)
            .map_err(|_| "a diff header that is not text".to_string())?
            .strip_prefix(':')
            .ok_or_else(|| {
                format!(
                    "a diff header without its colon: {:?}",
                    String::from_utf8_lossy(header)
                )
            })?;
        let parts: Vec<&str> = header.split(' ').collect();
        let [old_mode, new_mode, old, new, _status] = parts[..] else {
            return Err(format!("a diff header of {} fields", parts.len()));
        };
        let path = fields
            .next()
            .ok_or_else(|| "a diff header without its path".to_string())?;
        let oid = |s: &str| (!s.bytes().all(|b| b == b'0')).then(|| s.to_string());
        diffs.push(RawDiff {
            path: path.to_vec(),
            old_mode: old_mode.to_string(),
            new_mode: new_mode.to_string(),
            old: oid(old),
            new: oid(new),
        });
    }
    Ok(diffs)
}

pub(crate) fn classify(diff: &RawDiff, attribute: Option<&str>) -> ProvEntryClass {
    match attribute {
        Some("generated") => return ProvEntryClass::Generated,
        Some("mechanical") => return ProvEntryClass::Mechanical,
        Some("content") => return ProvEntryClass::Content,
        _ => {}
    }
    if diff.old.is_some() && diff.old == diff.new && diff.old_mode != diff.new_mode {
        return ProvEntryClass::Mechanical;
    }
    let path = diff.path.as_slice();
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    if name == b"Cargo.lock" || GENERATED_FILES.iter().any(|f| f.as_bytes() == path) {
        ProvEntryClass::Generated
    } else {
        ProvEntryClass::Content
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitInfo {
    pub(crate) id: String,
    pub(crate) parents: Vec<String>,
    pub(crate) tree: String,
    pub(crate) at_ms: i64,
    pub(crate) message: String,
}

pub(crate) fn parse_commit(id: &str, body: &[u8]) -> Result<CommitInfo, String> {
    let text = String::from_utf8_lossy(body);
    let (headers, message) = text.split_once("\n\n").unwrap_or((&text, ""));
    let (mut parents, mut tree, mut at_ms) = (Vec::new(), None, None);
    for line in headers.lines() {
        if let Some(oid) = line.strip_prefix("tree ") {
            tree = Some(oid.to_string());
        } else if let Some(oid) = line.strip_prefix("parent ") {
            parents.push(oid.to_string());
        } else if let Some(who) = line.strip_prefix("committer ") {
            let mut words = who.rsplit(' ');
            let _zone = words.next();
            at_ms = words
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .map(|s| s.saturating_mul(1000));
        }
    }
    Ok(CommitInfo {
        id: id.to_string(),
        parents,
        tree: tree.ok_or_else(|| format!("commit {id} has no tree"))?,
        at_ms: at_ms.ok_or_else(|| format!("commit {id} has no committer time"))?,
        message: message.to_string(),
    })
}

pub(crate) fn parse_header(line: &str) -> Result<Option<(String, String, u64)>, String> {
    let line = line.trim_end_matches(['\n', '\r']);
    if line.ends_with(" missing") || line.ends_with(" ambiguous") {
        return Ok(None);
    }
    let bad = || format!("git cat-file answered {line:?}");
    let mut words = line.rsplitn(3, ' ');
    let (Some(size), Some(kind), Some(oid)) = (words.next(), words.next(), words.next()) else {
        return Err(bad());
    };
    if oid.is_empty() || oid.contains(' ') {
        return Err(bad());
    }
    let size = size.parse().map_err(|_| bad())?;
    Ok(Some((oid.to_string(), kind.to_string(), size)))
}

pub(crate) struct Objects {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Objects {
    fn start(git_dir: &str) -> Result<Self, String> {
        let mut child = crate::sources::controller_git()
            .args(["--git-dir", git_dir, "cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("run git cat-file: {e}"))?;
        let input = child.stdin.take().ok_or("git cat-file has no stdin")?;
        let output = BufReader::new(child.stdout.take().ok_or("git cat-file has no stdout")?);
        Ok(Self {
            child,
            input,
            output,
        })
    }

    fn ask(&mut self, command: &str) -> Result<Option<(String, String, u64)>, String> {
        if command.contains('\n') {
            return Ok(None);
        }
        writeln!(self.input, "{command}")
            .and_then(|()| self.input.flush())
            .map_err(|e| format!("ask git cat-file: {e}"))?;
        let mut line = String::new();
        self.output
            .read_line(&mut line)
            .map_err(|e| format!("read git cat-file: {e}"))?;
        parse_header(&line)
    }

    pub(crate) fn info(&mut self, object: &str) -> Result<Option<(String, String, u64)>, String> {
        self.ask(&format!("info {object}"))
    }

    pub(crate) fn contents(&mut self, object: &str) -> Result<Option<Vec<u8>>, String> {
        let Some((_, _, size)) = self.ask(&format!("contents {object}"))? else {
            return Ok(None);
        };
        let size = usize::try_from(size).map_err(|_| format!("{object} is too large"))?;
        let mut body = vec![0; size + 1];
        self.output
            .read_exact(&mut body)
            .map_err(|e| format!("read git cat-file: {e}"))?;
        body.pop();
        Ok(Some(body))
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) struct Repo {
    git_dir: String,
    objects: Objects,
}

impl Repo {
    pub(crate) fn open(git_dir: &str) -> Result<Self, String> {
        let repo = Self {
            git_dir: git_dir.to_string(),
            objects: Objects::start(git_dir)?,
        };
        repo.git(&["rev-parse", "--git-dir"])
            .map_err(|e| format!("{git_dir} is no git repository: {e}"))?;
        Ok(repo)
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = crate::sources::controller_git()
            .args(["--git-dir", &self.git_dir])
            .args(args)
            .output()
            .map_err(|e| format!("run git: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git {}: {}",
                args.first().copied().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(out.stdout)
    }

    fn lines(&self, args: &[&str]) -> Result<Vec<String>, String> {
        Ok(String::from_utf8_lossy(&self.git(args)?)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub(crate) fn resolve(&self, name: &str) -> Option<String> {
        self.lines(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ])
        .ok()?
        .into_iter()
        .next()
    }

    pub(crate) fn commit(&mut self, id: &str) -> Result<CommitInfo, String> {
        let body = self
            .objects
            .contents(id)?
            .ok_or_else(|| format!("commit {id} is missing"))?;
        parse_commit(id, &body)
    }

    pub(crate) fn first_parents(&self, main: &str) -> Result<Vec<String>, String> {
        self.lines(&["rev-list", "--first-parent", "--reverse", main, "--"])
    }

    pub(crate) fn only_in(&self, tip: &str, exclude: &str) -> Result<Vec<String>, String> {
        self.lines(&[
            "rev-list",
            "--reverse",
            "--topo-order",
            tip,
            &format!("^{exclude}"),
            "--",
        ])
    }

    pub(crate) fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        self.lines(&["merge-base", a, b]).ok()?.into_iter().next()
    }

    pub(crate) fn branches(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        let mut found: Vec<(String, String)> = self
            .lines(&["for-each-ref", "--format=%(objectname) %(refname)", prefix])?
            .into_iter()
            .filter_map(|l| {
                let (oid, name) = l.split_once(' ')?;
                Some((
                    name.strip_prefix("refs/heads/")?.to_string(),
                    oid.to_string(),
                ))
            })
            .collect();
        found.sort();
        Ok(found)
    }

    pub(crate) fn diff(&self, from: &str, to: &str) -> Result<Vec<RawDiff>, String> {
        parse_raw(&self.git(&["diff-tree", "-r", "-z", "--no-renames", from, to])?)
    }

    pub(crate) fn attributes(
        &mut self,
        commit: &str,
        paths: &[&[u8]],
    ) -> Result<HashMap<Vec<u8>, String>, String> {
        if paths.is_empty()
            || self
                .objects
                .info(&format!("{commit}:.gitattributes"))?
                .is_none()
        {
            return Ok(HashMap::new());
        }
        let mut child = crate::sources::controller_git()
            .args(["--git-dir", &self.git_dir, "check-attr", "-z", "--stdin"])
            .arg(format!("--source={commit}"))
            .arg("spawn-prov")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("run git check-attr: {e}"))?;
        let mut input = Vec::new();
        for p in paths {
            input.extend_from_slice(p);
            input.push(0);
        }
        let mut stdin = child.stdin.take().ok_or("git check-attr has no stdin")?;
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let out = child
            .wait_with_output()
            .map_err(|e| format!("run git check-attr: {e}"))?;
        let _ = writer.join();
        if !out.status.success() {
            return Err(format!(
                "git check-attr: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
        Ok(fields
            .chunks_exact(3)
            .filter_map(|t| {
                let v = String::from_utf8_lossy(t[2]).into_owned();
                (!matches!(v.as_str(), "unspecified" | "unset" | "set")).then(|| (t[0].to_vec(), v))
            })
            .collect())
    }

    pub(crate) fn blob_size(&mut self, oid: &str) -> Result<Option<i64>, String> {
        Ok(match self.objects.info(oid)? {
            Some((_, kind, size)) if kind == "blob" => i64::try_from(size).ok(),
            _ => None,
        })
    }

    pub(crate) fn object_at(&mut self, commit: &str, path: &str) -> Result<Option<String>, String> {
        if path.is_empty() || path.starts_with('"') {
            return Ok(None);
        }
        Ok(self
            .objects
            .info(&format!("{commit}:{path}"))?
            .map(|(oid, ..)| oid))
    }

    pub(crate) fn subtree(&mut self, commit: &str, name: &str) -> Result<Option<String>, String> {
        Ok(match self.objects.info(&format!("{commit}:{name}"))? {
            Some((oid, kind, _)) if kind == "tree" => Some(oid),
            _ => None,
        })
    }
}

fn diff_entry(diff: &RawDiff, size: Option<i64>, attr: Option<&str>) -> ProvEntryInput {
    ProvEntryInput {
        path: stored_path(&diff.path),
        before: diff.old.as_deref().map(git1),
        after: diff.new.as_deref().map(git1),
        size,
        class: classify(diff, attr),
        origin: None,
    }
}

pub(crate) fn entries(
    repo: &mut Repo,
    base: Option<&str>,
    result: &str,
    also: &[String],
) -> Result<Vec<ProvEntryInput>, String> {
    let mut diffs = repo.diff(base.unwrap_or(EMPTY_TREE), result)?;
    for other in also {
        let differs: HashSet<Vec<u8>> = repo
            .diff(other, result)?
            .into_iter()
            .map(|d| d.path)
            .collect();
        diffs.retain(|d| differs.contains(&d.path));
    }
    if diffs.len() > FOLD_OVER {
        return fold(repo, base, result, &diffs);
    }
    let paths: Vec<&[u8]> = diffs.iter().map(|d| d.path.as_slice()).collect();
    let attrs = repo.attributes(result, &paths)?;
    let mut out = Vec::with_capacity(diffs.len());
    for d in &diffs {
        let size = match &d.new {
            Some(oid) if d.new_mode != "160000" => repo.blob_size(oid)?,
            _ => None,
        };
        out.push(diff_entry(d, size, attrs.get(&d.path).map(String::as_str)));
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn fold(
    repo: &mut Repo,
    base: Option<&str>,
    result: &str,
    diffs: &[RawDiff],
) -> Result<Vec<ProvEntryInput>, String> {
    let (mut out, mut dirs) = (Vec::new(), BTreeSet::new());
    for d in diffs {
        match d.path.iter().position(|&b| b == b'/') {
            Some(at) => {
                dirs.insert(d.path[..at].to_vec());
            }
            None => out.push(diff_entry(d, None, None)),
        }
    }
    for dir in dirs {
        let name = String::from_utf8_lossy(&dir).into_owned();
        let before = base.map(|b| repo.subtree(b, &name)).transpose()?.flatten();
        let after = repo.subtree(result, &name)?;
        if before.is_some() && before == after {
            continue;
        }
        out.push(ProvEntryInput {
            path: stored_path(&dir),
            before: before.as_deref().map(git1),
            after: after.as_deref().map(git1),
            size: None,
            class: ProvEntryClass::Tree,
            origin: None,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    Merge {
        merge: String,
        trailer_task: Option<i64>,
        merge_base: String,
    },
    FirstParent,
    Branch {
        branch: String,
        merge_base: String,
    },
}

impl Found {
    fn landing_task(&self, v2_commits: &HashMap<String, (CasDigest, CommitV2)>) -> Option<i64> {
        match self {
            Self::Merge {
                merge,
                trailer_task,
                ..
            } => main_landing_task(v2_commits, merge, *trailer_task),
            Self::FirstParent | Self::Branch { .. } => None,
        }
    }
}

fn main_landing_task(
    v2_commits: &HashMap<String, (CasDigest, CommitV2)>,
    commit_id: &str,
    trailer_task: Option<i64>,
) -> Option<i64> {
    if let Some((_, v2)) = v2_commits.get(commit_id) {
        matches!(v2.intent.origin, CommitOrigin::Land {})
            .then_some(v2.intent.task_id)
            .flatten()
    } else {
        trailer_task
    }
}

#[derive(Debug, Clone)]
enum Item {
    Checkpoint {
        commit: CommitInfo,
        execution: Option<String>,
        found: Found,
    },
    Main {
        commit: CommitInfo,
        trailers: Trailers,
        checkpoints: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) edits: usize,
    pub(crate) lands: usize,
    pub(crate) imports: usize,
    pub(crate) known: usize,
}

impl Summary {
    pub(crate) fn recorded(&self) -> usize {
        self.edits + self.lands + self.imports
    }
}

#[derive(Default)]
struct Known {
    results: HashMap<String, i64>,
    revs: HashMap<String, i32>,
    change_ids: HashMap<i64, String>,
    entries: HashMap<i64, Vec<(String, Option<String>)>>,
}

impl Known {
    fn load(store: &PostgresStore, domain: &str) -> Result<Self, String> {
        let mut known = Self::default();
        for row in store.prov_recorded(domain).map_err(|e| e.to_string())? {
            if let Some(result) = row.result_now {
                known.results.entry(result).or_insert(row.id);
            }
            let rev = known.revs.entry(row.change_id.clone()).or_insert(0);
            *rev = (*rev).max(row.rev);
            known.change_ids.insert(row.id, row.change_id);
        }
        Ok(known)
    }

    fn holds(&self, commit: &str) -> bool {
        self.results.contains_key(&git1(commit))
    }

    fn next_rev(&self, change_id: &str) -> i32 {
        self.revs.get(change_id).copied().unwrap_or(0) + 1
    }

    fn note(&mut self, id: i64, change: &ProvChangeInput, entries: &[ProvEntryInput]) {
        self.results.insert(change.result.clone(), id);
        self.revs.insert(change.change_id.clone(), change.rev);
        self.change_ids.insert(id, change.change_id.clone());
        self.entries.insert(
            id,
            entries
                .iter()
                .map(|e| (e.path.clone(), e.after.clone()))
                .collect(),
        );
    }
}

fn plan(repo: &mut Repo, known: &Known, summary: &mut Summary) -> Result<Vec<Item>, String> {
    let main = repo
        .resolve(MAIN)
        .ok_or_else(|| format!("the repository has no {MAIN}"))?;
    let (mut items, mut planned) = (Vec::new(), HashSet::new());
    for id in repo.first_parents(&main)? {
        if known.holds(&id) {
            summary.known += 1;
            continue;
        }
        let commit = repo.commit(&id)?;
        if let Some(Checkpoint { execution }) = checkpoint_execution(&commit.message) {
            planned.insert(id);
            items.push(Item::Checkpoint {
                commit,
                execution,
                found: Found::FirstParent,
            });
            continue;
        }
        let tr = trailers(&commit.message);
        let mut checkpoints = Vec::new();
        if let [first, others @ ..] = commit.parents.as_slice() {
            for other in others {
                let merge_base = repo.merge_base(first, other).unwrap_or_default();
                for brought in repo.only_in(other, first)? {
                    let info = repo.commit(&brought)?;
                    let Some(Checkpoint { execution }) = checkpoint_execution(&info.message) else {
                        continue;
                    };
                    checkpoints.push(brought.clone());
                    if known.holds(&brought) || !planned.insert(brought) {
                        continue;
                    }
                    items.push(Item::Checkpoint {
                        commit: info,
                        execution,
                        found: Found::Merge {
                            merge: commit.id.clone(),
                            trailer_task: tr.task,
                            merge_base: merge_base.clone(),
                        },
                    });
                }
            }
        }
        items.push(Item::Main {
            commit,
            trailers: tr,
            checkpoints,
        });
    }
    for (branch, tip) in repo.branches(BRANCHES)? {
        let commits = repo.only_in(&tip, &main)?;
        if commits.is_empty() {
            continue;
        }
        let merge_base = repo.merge_base(&main, &tip).unwrap_or_default();
        for id in commits {
            if known.holds(&id) || planned.contains(&id) {
                continue;
            }
            let commit = repo.commit(&id)?;
            let Some(Checkpoint { execution }) = checkpoint_execution(&commit.message) else {
                continue;
            };
            planned.insert(id);
            items.push(Item::Checkpoint {
                commit,
                execution,
                found: Found::Branch {
                    branch: branch.clone(),
                    merge_base: merge_base.clone(),
                },
            });
        }
    }
    Ok(items)
}

fn sort_dedup<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v.dedup();
    v
}

struct Facts {
    executions: HashMap<String, String>,
    agent_tasks: HashMap<String, Vec<(i64, i64)>>,
    tasks: HashMap<i64, ProvTaskFacts>,
    briefs: HashMap<i64, String>,
}

impl Facts {
    fn load(
        store: &PostgresStore,
        v2_commits: &HashMap<String, (CasDigest, CommitV2)>,
        items: &[Item],
    ) -> Result<Self, String> {
        let err = |e: spawn_core::port::StoreError| e.to_string();
        let exec_ids = sort_dedup(
            items
                .iter()
                .filter_map(|i| match i {
                    Item::Checkpoint { execution, .. } => execution.clone(),
                    Item::Main { .. } => None,
                })
                .collect(),
        );
        let executions = store.prov_execution_agents(&exec_ids).map_err(err)?;
        let mut agents: Vec<String> = executions.values().cloned().collect();
        for item in items {
            if let Item::Checkpoint {
                found: Found::Branch { branch, .. },
                ..
            } = item
            {
                agents.push(branch_agent(branch).to_string());
            }
        }
        let mut agent_tasks: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
        for (agent, task, at) in store.prov_agent_tasks(&sort_dedup(agents)).map_err(err)? {
            agent_tasks.entry(agent).or_default().push((at, task));
        }
        let mut tasks: Vec<i64> = agent_tasks.values().flatten().map(|(_, t)| *t).collect();
        let mut landed = Vec::new();
        for item in items {
            match item {
                Item::Main {
                    commit, trailers, ..
                } => {
                    if let Some(t) = main_landing_task(v2_commits, &commit.id, trailers.task) {
                        tasks.push(t);
                        landed.push(t);
                    }
                }
                Item::Checkpoint { commit, found, .. } => {
                    if let Some((_, v2)) = v2_commits.get(&commit.id) {
                        tasks.extend(v2.intent.task_id);
                    } else {
                        tasks.extend(found.landing_task(v2_commits));
                    }
                }
            }
        }
        Ok(Self {
            executions,
            agent_tasks,
            briefs: store.prov_task_briefs(&sort_dedup(landed)).map_err(err)?,
            tasks: store.prov_task_facts(&sort_dedup(tasks)).map_err(err)?,
        })
    }

    fn task_at(&self, agent: &str, at_ms: i64) -> Option<i64> {
        self.agent_tasks
            .get(agent)?
            .iter()
            .rev()
            .find(|(created, _)| *created <= at_ms)
            .map(|(_, t)| *t)
    }
}

fn branch_agent(branch: &str) -> &str {
    branch.strip_prefix("spawn/").unwrap_or(branch)
}

fn checkpoint_change(
    domain: &str,
    known: &Known,
    facts: &Facts,
    v2_commits: &HashMap<String, (CasDigest, CommitV2)>,
    commit: &CommitInfo,
    execution: Option<&String>,
    found: &Found,
) -> ProvChangeInput {
    let logged = execution.and_then(|e| facts.executions.get(e));
    let landing_task = found.landing_task(v2_commits);
    let fallback = match found {
        Found::Branch { branch, .. } => Some(branch_agent(branch).to_string()),
        _ => landing_task
            .and_then(|t| facts.tasks.get(&t))
            .map(|t| t.agent_id.clone()),
    };
    let (agent, attributed) = logged.map_or_else(
        || {
            (
                fallback.unwrap_or_else(|| UNKNOWN_AGENT.to_string()),
                ProvAttributionSource::Inferred,
            )
        },
        |a| (a.clone(), ProvAttributionSource::Host),
    );
    let task = landing_task.or_else(|| facts.task_at(&agent, commit.at_ms));
    let key = match (task, found) {
        (Some(t), _) => edit_task_key(t),
        (None, Found::Branch { branch, merge_base }) => edit_branch_key(branch, merge_base),
        (None, Found::Merge { merge_base, .. }) => edit_branch_key(
            &if agent == UNKNOWN_AGENT {
                UNKNOWN_AGENT.to_string()
            } else {
                format!("spawn/{agent}")
            },
            merge_base,
        ),
        (None, Found::FirstParent) => edit_branch_key(
            "main",
            commit.parents.first().map_or(EMPTY_TREE, String::as_str),
        ),
    };
    let cid = change_id(domain, &key);
    let tf = task.and_then(|t| facts.tasks.get(&t));
    ProvChangeInput {
        rev: known.next_rev(&cid),
        change_id: cid,
        kind: ProvChangeKind::Edit,
        domain: domain.to_string(),
        agent_id: agent,
        execution_id: execution.cloned(),
        task_id: task,
        preset_id: tf.and_then(|t| t.preset_id.clone()),
        model_label: tf.and_then(|t| t.model_label.clone()),
        transcript_ref: None,
        attributed,
        base: git1(commit.parents.first().map_or(EMPTY_TREE, String::as_str)),
        result: git1(&commit.id),
        boundary: ProvBoundary::Checkpoint,
        at_ms: commit.at_ms,
    }
}

fn main_change(
    domain: &str,
    known: &Known,
    facts: &Facts,
    commit: &CommitInfo,
    tr: &Trailers,
) -> ProvChangeInput {
    let base = git1(commit.parents.first().map_or(EMPTY_TREE, String::as_str));
    let (kind, key, agent, attributed, boundary) = match tr.task {
        Some(task) => {
            let head = tr
                .head
                .clone()
                .or_else(|| commit.parents.get(1).cloned())
                .unwrap_or_else(|| commit.id.clone());
            let (agent, attr) = facts.tasks.get(&task).map_or_else(
                || (UNKNOWN_AGENT.to_string(), ProvAttributionSource::Inferred),
                |f| (f.agent_id.clone(), ProvAttributionSource::Host),
            );
            (
                ProvChangeKind::Land,
                land_key(task, &head),
                agent,
                attr,
                ProvBoundary::Land,
            )
        }
        None => (
            ProvChangeKind::Import,
            import_key(&commit.id),
            IMPORTED_AGENT.to_string(),
            ProvAttributionSource::Imported,
            ProvBoundary::Backfill,
        ),
    };
    let cid = change_id(domain, &key);
    let tf = tr.task.and_then(|t| facts.tasks.get(&t));
    ProvChangeInput {
        rev: known.next_rev(&cid),
        change_id: cid,
        kind,
        domain: domain.to_string(),
        agent_id: agent,
        execution_id: None,
        task_id: tr.task,
        preset_id: tf.and_then(|t| t.preset_id.clone()),
        model_label: tf.and_then(|t| t.model_label.clone()),
        transcript_ref: None,
        attributed,
        base,
        result: git1(&commit.id),
        boundary,
        at_ms: commit.at_ms,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitV2ProvenanceFacts {
    pub(crate) kind: ProvChangeKind,
    pub(crate) boundary: ProvBoundary,
    pub(crate) agent_id: String,
    pub(crate) execution_id: Option<String>,
    pub(crate) task_id: Option<i64>,
    pub(crate) preset_id: Option<String>,
    pub(crate) model_label: Option<String>,
    pub(crate) transcript_ref: Option<String>,
    pub(crate) attributed: ProvAttributionSource,
    pub(crate) at_ms: i64,
}

pub(crate) fn project_commit_v2_facts(commit: &CommitV2) -> CommitV2ProvenanceFacts {
    let (kind, boundary, attributed) = match commit.intent.origin {
        CommitOrigin::Work { change, boundary } => (
            match change {
                WorkChange::Edit => ProvChangeKind::Edit,
                WorkChange::Derive => ProvChangeKind::Derive,
                WorkChange::Revert => ProvChangeKind::Revert,
            },
            match boundary {
                WorkBoundary::Checkpoint => ProvBoundary::Checkpoint,
                WorkBoundary::Submit => ProvBoundary::Submit,
                WorkBoundary::Job => ProvBoundary::Job,
            },
            ProvAttributionSource::Host,
        ),
        CommitOrigin::Land {} => (
            ProvChangeKind::Land,
            ProvBoundary::Land,
            ProvAttributionSource::Host,
        ),
        CommitOrigin::Import {} => (
            ProvChangeKind::Import,
            ProvBoundary::Backfill,
            ProvAttributionSource::Imported,
        ),
    };
    let (agent_id, execution_id, model_label, preset_id) = match &commit.actor {
        CommitActor::Agent {
            id,
            execution_id,
            model_label,
            preset_id,
        } => (
            id.clone(),
            execution_id.clone(),
            model_label.clone(),
            preset_id.clone(),
        ),
        CommitActor::Human { id } | CommitActor::System { id } => (id.clone(), None, None, None),
    };
    CommitV2ProvenanceFacts {
        kind,
        boundary,
        agent_id,
        execution_id,
        task_id: commit.intent.task_id,
        preset_id,
        model_label,
        transcript_ref: commit.intent.transcript_ref.clone(),
        attributed,
        at_ms: commit.at_ms,
    }
}

pub(crate) fn commit_v2_change_id(
    domain: &str,
    commit_digest: &CasDigest,
    commit: &CommitV2,
) -> String {
    let key = match (commit.intent.origin, commit.intent.task_id) {
        (CommitOrigin::Land {}, Some(task)) => land_key(
            task,
            &commit.parents.get(1).unwrap_or(commit_digest).to_string(),
        ),
        (CommitOrigin::Import {}, _) => import_key(&commit_digest.to_string()),
        (
            CommitOrigin::Work {
                change: WorkChange::Edit,
                ..
            },
            Some(task),
        ) => edit_task_key(task),
        (CommitOrigin::Work { change, .. }, Some(task)) => {
            format!("{}:task:{task}", change.as_str())
        }
        (origin, None) => {
            let kind_str = match origin {
                CommitOrigin::Work { change, .. } => change.as_str(),
                CommitOrigin::Land {} => "land",
                CommitOrigin::Import {} => "import",
            };
            format!("{kind_str}:actor:{}:{commit_digest}", commit.actor.id())
        }
    };
    change_id(domain, &key)
}

pub(crate) fn project_commit_v2_change(
    domain: &str,
    commit_digest: &CasDigest,
    commit: &CommitV2,
    rev: i32,
    base_override: Option<&str>,
    result_override: Option<&str>,
) -> ProvChangeInput {
    let f = project_commit_v2_facts(commit);
    let base = base_override.map_or_else(
        || {
            commit
                .parents
                .first()
                .cloned()
                .unwrap_or_else(empty_tree_digest)
                .to_string()
        },
        str::to_string,
    );
    let result = result_override.map_or_else(|| commit_digest.to_string(), str::to_string);
    ProvChangeInput {
        change_id: commit_v2_change_id(domain, commit_digest, commit),
        rev,
        kind: f.kind,
        domain: domain.to_string(),
        agent_id: f.agent_id,
        execution_id: f.execution_id,
        task_id: f.task_id,
        preset_id: f.preset_id,
        model_label: f.model_label,
        transcript_ref: f.transcript_ref,
        attributed: f.attributed,
        base,
        result,
        boundary: f.boundary,
        at_ms: f.at_ms,
    }
}

fn open_existing_d6_cas(path: &Path) -> Result<Option<CasStore>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("inspect D6 CAS at {}: {e}", path.display())),
        Ok(m) if !m.is_dir() => {
            return Err(format!("D6 CAS path {} is not a directory", path.display()));
        }
        Ok(_) => {}
    }
    let marker = path.join(CAS_MARKER);
    match std::fs::symlink_metadata(&marker) {
        Err(e) => {
            return Err(format!(
                "invalid D6 CAS store at {} (missing or unreadable {CAS_MARKER}: {e})",
                path.display()
            ));
        }
        Ok(m) if !m.is_file() => {
            return Err(format!(
                "invalid D6 CAS marker at {}: not a regular file",
                marker.display()
            ));
        }
        Ok(_) => {}
    }
    CasStore::open(path)
        .map(Some)
        .map_err(|e| format!("open D6 CAS at {}: {e}", path.display()))
}

fn open_d6_cas_with_config(
    root: Option<&Path>,
    d6_cfg: &crate::config::D6RuntimeConfig,
    configured: crate::config::WorkspaceBackend,
) -> Result<Option<CasStore>, String> {
    let cas_dir = if let Some(dir) = &d6_cfg.cas_dir {
        Some(dir.clone())
    } else {
        root.map(|r| match configured {
            crate::config::WorkspaceBackend::D6 => d6_cfg.effective_cas_dir(r),
        })
    };
    cas_dir.map_or(Ok(None), |d| open_existing_d6_cas(&d))
}

fn lookup_commit_v2(
    store: &PostgresStore,
    cas: Option<&CasStore>,
    git_oid: &str,
) -> Result<Option<(CasDigest, CommitV2)>, String> {
    let Some(row) = store
        .get_snapshot_by_oid(git_oid)
        .map_err(|e| format!("lookup D6 snapshot for commit {git_oid}: {e}"))?
    else {
        return Ok(None);
    };
    let cas = cas.ok_or_else(|| {
        format!(
            "D6 snapshot {} exists for commit {git_oid}, but D6 CAS is unavailable (pass --root or set SPAWN_D6_CAS_DIR)",
            row.id
        )
    })?;
    let digest = CasDigest::parse(&row.id).map_err(|e| {
        format!(
            "invalid D6 snapshot digest {:?} for commit {git_oid}: {e}",
            row.id
        )
    })?;
    match cas
        .get_commit_object(&digest)
        .map_err(|e| format!("read D6 commit object {digest} for commit {git_oid}: {e}"))?
    {
        CommitObject::V2(c) => Ok(Some((digest, c))),
        CommitObject::V1(_) => Ok(None),
    }
}

fn load_commit_v2_map(
    store: &PostgresStore,
    cas: Option<&CasStore>,
    items: &[Item],
) -> Result<HashMap<String, (CasDigest, CommitV2)>, String> {
    let (mut out, mut seen) = (HashMap::new(), HashSet::new());
    for item in items {
        let (commit_oid, merge_oid) = match item {
            Item::Checkpoint {
                commit,
                found: Found::Merge { merge, .. },
                ..
            } => (commit.id.as_str(), Some(merge.as_str())),
            Item::Checkpoint { commit, .. } | Item::Main { commit, .. } => {
                (commit.id.as_str(), None)
            }
        };
        for oid in std::iter::once(commit_oid).chain(merge_oid) {
            if seen.insert(oid)
                && let Some(v2) = lookup_commit_v2(store, cas, oid)?
            {
                out.insert(oid.to_string(), v2);
            }
        }
    }
    Ok(out)
}

fn commit_v2_for_item(
    v2_commits: &HashMap<String, (CasDigest, CommitV2)>,
    domain: &str,
    known: &Known,
    commit: &CommitInfo,
) -> Option<ProvChangeInput> {
    let (digest, v2) = v2_commits.get(&commit.id)?;
    let rev = known.next_rev(&commit_v2_change_id(domain, digest, v2));
    let base = git1(commit.parents.first().map_or(EMPTY_TREE, String::as_str));
    let result = git1(&commit.id);
    Some(project_commit_v2_change(
        domain,
        digest,
        v2,
        rev,
        Some(&base),
        Some(&result),
    ))
}

fn includes(
    store: &PostgresStore,
    known: &mut Known,
    checkpoints: &[String],
    entries: &mut [ProvEntryInput],
) -> Result<Vec<ProvEdgeInput>, String> {
    let rows: Vec<i64> = checkpoints
        .iter()
        .filter_map(|c| known.results.get(&git1(c)).copied())
        .collect();
    let missing: Vec<i64> = rows
        .iter()
        .copied()
        .filter(|r| !known.entries.contains_key(r))
        .collect();
    if !missing.is_empty() {
        for e in store.prov_entries_of(&missing).map_err(|e| e.to_string())? {
            known
                .entries
                .entry(e.change)
                .or_default()
                .push((e.path, e.after));
        }
        for r in missing {
            known.entries.entry(r).or_default();
        }
    }
    let mut origin: HashMap<(&str, Option<&str>), i64> = HashMap::new();
    for r in &rows {
        for (p, after) in &known.entries[r] {
            origin.insert((p.as_str(), after.as_deref()), *r);
        }
    }
    for e in entries.iter_mut() {
        if e.after.is_some() && e.class != ProvEntryClass::Tree {
            e.origin = origin.get(&(e.path.as_str(), e.after.as_deref())).copied();
        }
    }
    let cids: BTreeSet<&String> = rows
        .iter()
        .filter_map(|r| known.change_ids.get(r))
        .collect();
    Ok(cids
        .into_iter()
        .map(|cid| ProvEdgeInput {
            kind: ProvEdgeKind::Includes,
            dst: cid.clone(),
            detail: json!({"select": "all"}),
            at_ms: None,
        })
        .collect())
}

fn supersedes(
    store: &PostgresStore,
    repo: &mut Repo,
    domain: &str,
    facts: &Facts,
    task: i64,
    commit: &str,
    entries: &[ProvEntryInput],
) -> Result<Vec<ProvEdgeInput>, String> {
    let Some(brief) = facts.briefs.get(&task) else {
        return Ok(Vec::new());
    };
    let mut edges = Vec::new();
    for Directive { kind, task: target } in directives(brief) {
        if target == task {
            continue;
        }
        let lands: Vec<ProvChangeRecord> = store
            .prov_changes_for_task(target)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|c| c.kind == ProvChangeKind::Land && c.domain == domain)
            .collect();
        if lands.is_empty() {
            continue;
        }
        let (reason, evidence) = match kind {
            DirectiveKind::Reverts => (
                REASON_DEFECT,
                if restores(store, repo, &lands, commit, entries)? {
                    EVIDENCE_LEVEL1
                } else {
                    EVIDENCE_UNVERIFIED
                },
            ),
            DirectiveKind::Fixes => (REASON_DEFECT, EVIDENCE_FIXES),
            DirectiveKind::Supersedes(r) => (r.as_str(), EVIDENCE_SUPERSEDES),
        };
        let cids: BTreeSet<&str> = lands.iter().map(|l| l.change_id.as_str()).collect();
        for cid in cids {
            edges.push(ProvEdgeInput {
                kind: ProvEdgeKind::Supersedes,
                dst: cid.to_string(),
                detail: json!({"reason": reason, "evidence": evidence, "target_task": target}),
                at_ms: None,
            });
        }
    }
    Ok(edges)
}

fn restores(
    store: &PostgresStore,
    repo: &mut Repo,
    lands: &[ProvChangeRecord],
    commit: &str,
    entries: &[ProvEntryInput],
) -> Result<bool, String> {
    let mut ids: Vec<i64> = lands.iter().map(|l| l.id).collect();
    ids.sort_unstable();
    let mut before: BTreeMap<String, Option<String>> = BTreeMap::new();
    for e in store.prov_entries_of(&ids).map_err(|e| e.to_string())? {
        if e.class != ProvEntryClass::Generated {
            before.entry(e.path).or_insert(e.before);
        }
    }
    let touched: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    if before.is_empty() || !touches_any(before.keys().map(String::as_str), &touched) {
        return Ok(false);
    }
    for (path, digest) in &before {
        if path.starts_with('"') || &repo.object_at(commit, path)?.map(|o| git1(&o)) != digest {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn touches_any<'a>(landed: impl IntoIterator<Item = &'a str>, touched: &[&str]) -> bool {
    let top = |p: &'a str| p.split_once('/').map_or(p, |(t, _)| t);
    let paths: HashSet<&str> = touched.iter().copied().collect();
    let tops: HashSet<&str> = touched
        .iter()
        .filter(|p| p.contains('/'))
        .map(|p| p.split_once('/').map_or(*p, |(t, _)| t))
        .collect();
    landed.into_iter().any(|p| {
        paths.contains(p)
            || (p.contains('/') && paths.contains(top(p)))
            || (!p.contains('/') && tops.contains(p))
    })
}

pub(crate) fn oversized_entries(
    root: &Path,
    agent: &str,
    entries: &[ProvEntryInput],
) -> Vec<ProvEntryInput> {
    let taken: HashSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    spawn_host::workspace_rules::oversized_record(root, agent)
        .into_iter()
        .filter_map(|f| {
            let digest = f.digest?;
            let path = stored_path(f.path.as_bytes());
            (!taken.contains(path.as_str())).then(|| ProvEntryInput {
                path,
                before: None,
                after: Some(digest),
                size: i64::try_from(f.size).ok(),
                class: ProvEntryClass::Content,
                origin: None,
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn index(
    store: &PostgresStore,
    repo: &mut Repo,
    domain: &str,
) -> Result<Summary, String> {
    index_with(store, repo, domain, None)
}

pub(crate) fn index_with(
    store: &PostgresStore,
    repo: &mut Repo,
    domain: &str,
    root: Option<&Path>,
) -> Result<Summary, String> {
    let d6_cfg = crate::config::D6RuntimeConfig::from_env()?;
    let configured = crate::config::workspace_backend(
        crate::config::env_value("SPAWN_WORKSPACE_BACKEND").as_deref(),
    )?;
    index_with_d6_config(store, repo, domain, root, &d6_cfg, configured)
}

fn index_with_d6_config(
    store: &PostgresStore,
    repo: &mut Repo,
    domain: &str,
    root: Option<&Path>,
    d6_cfg: &crate::config::D6RuntimeConfig,
    configured: crate::config::WorkspaceBackend,
) -> Result<Summary, String> {
    let mut known = Known::load(store, domain)?;
    let mut summary = Summary::default();
    let items = plan(repo, &known, &mut summary)?;
    if items.is_empty() {
        return Ok(summary);
    }
    let cas = open_d6_cas_with_config(root, d6_cfg, configured)?;
    let v2_commits = load_commit_v2_map(store, cas.as_ref(), &items)?;
    let facts = Facts::load(store, &v2_commits, &items)?;
    let tip = repo.resolve(MAIN);
    for item in &items {
        let (change, entries, edges) = match item {
            Item::Checkpoint {
                commit,
                execution,
                found,
            } => {
                let change = commit_v2_for_item(&v2_commits, domain, &known, commit)
                    .unwrap_or_else(|| {
                        checkpoint_change(
                            domain,
                            &known,
                            &facts,
                            &v2_commits,
                            commit,
                            execution.as_ref(),
                            found,
                        )
                    });
                let entries = entries(
                    repo,
                    commit.parents.first().map(String::as_str),
                    &commit.id,
                    commit.parents.get(1..).unwrap_or_default(),
                )?;
                summary.edits += 1;
                (change, entries, Vec::new())
            }
            Item::Main {
                commit,
                trailers,
                checkpoints,
            } => {
                let change = commit_v2_for_item(&v2_commits, domain, &known, commit)
                    .unwrap_or_else(|| main_change(domain, &known, &facts, commit, trailers));
                let mut entries = entries(
                    repo,
                    commit.parents.first().map(String::as_str),
                    &commit.id,
                    &[],
                )?;
                let mut edges = includes(store, &mut known, checkpoints, &mut entries)?;
                if let (ProvChangeKind::Land, Some(task)) = (change.kind, change.task_id) {
                    edges.extend(supersedes(
                        store, repo, domain, &facts, task, &commit.id, &entries,
                    )?);
                    if let Some(root) = root
                        && tip.as_deref() == Some(commit.id.as_str())
                        && let Some(agent) = facts.tasks.get(&task).map(|t| &t.agent_id)
                    {
                        let more = oversized_entries(root, agent, &entries);
                        if !more.is_empty() {
                            entries.extend(more);
                            entries.sort_by(|a, b| a.path.cmp(&b.path));
                        }
                    }
                }
                match change.kind {
                    ProvChangeKind::Land => summary.lands += 1,
                    _ => summary.imports += 1,
                }
                (change, entries, edges)
            }
        };
        let id = store
            .record_change(&change, &entries, &edges)
            .map_err(|e| {
                format!(
                    "record {} rev {} ({}): {e}",
                    change.change_id, change.rev, change.result
                )
            })?;
        known.note(id, &change, &entries);
    }
    Ok(summary)
}

#[cfg(test)]
mod commit_v2_tests {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use spawn_cas::{CommitIntent, CommitOrigin, GitOid, Store};
    use spawn_core::id::BranchName;
    use spawn_core::port::{Commit, WorkspaceStore};
    use spawn_host::{
        CasMerkleStore, D6RefKind, D6StoreError, D6Workspace, InMemoryRefLedger, LedgerRef,
        LedgerSnapshot, PublishedSnapshot,
    };
    use spawn_postgres::{RefKind, SnapshotRow};

    use super::*;

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "spawn-cli-v2-prov-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_v2(origin: CommitOrigin, actor: CommitActor, message: &str) -> CommitV2 {
        CommitV2 {
            tree: empty_tree_digest(),
            parents: vec![],
            at_ms: 1_700_500_000_000,
            actor,
            intent: CommitIntent {
                origin,
                task_id: Some(321),
                transcript_ref: Some("transcript://321".to_string()),
                message: message.to_string(),
            },
            git_compat_body: None,
        }
    }

    fn agent_actor(id: &str, exec: &str, model: &str, preset: &str) -> CommitActor {
        CommitActor::Agent {
            id: id.into(),
            execution_id: Some(exec.into()),
            model_label: Some(model.into()),
            preset_id: Some(preset.into()),
        }
    }

    #[test]
    fn commit_v2_projection_actor_spoof_d6_cas_and_main_landing_matrix() {
        // 1. All 11 CommitOrigin variants + Agent/Human/System actors.
        let origins = [
            (WorkChange::Edit, ProvChangeKind::Edit),
            (WorkChange::Derive, ProvChangeKind::Derive),
            (WorkChange::Revert, ProvChangeKind::Revert),
        ];
        let bounds = [
            (WorkBoundary::Checkpoint, ProvBoundary::Checkpoint),
            (WorkBoundary::Submit, ProvBoundary::Submit),
            (WorkBoundary::Job, ProvBoundary::Job),
        ];
        let mut cases: Vec<_> = origins
            .into_iter()
            .flat_map(|(change, k)| {
                bounds.into_iter().map(move |(boundary, b)| {
                    (
                        CommitOrigin::Work { change, boundary },
                        k,
                        b,
                        ProvAttributionSource::Host,
                    )
                })
            })
            .collect();
        cases.push((
            CommitOrigin::Land {},
            ProvChangeKind::Land,
            ProvBoundary::Land,
            ProvAttributionSource::Host,
        ));
        cases.push((
            CommitOrigin::Import {},
            ProvChangeKind::Import,
            ProvBoundary::Backfill,
            ProvAttributionSource::Imported,
        ));
        for (origin, wk, wb, wa) in cases {
            let f = project_commit_v2_facts(&sample_v2(
                origin,
                agent_actor("worker-1", "exec-1", "claude-sonnet", "default"),
                "m",
            ));
            assert_eq!((f.kind, f.boundary, f.attributed), (wk, wb, wa));
            assert_eq!(
                (f.agent_id.as_str(), f.execution_id.as_deref(), f.task_id),
                ("worker-1", Some("exec-1"), Some(321))
            );
        }
        let hf = project_commit_v2_facts(&sample_v2(
            CommitOrigin::Land {},
            CommitActor::Human { id: "alice".into() },
            "h",
        ));
        assert_eq!(
            (
                hf.agent_id.as_str(),
                hf.execution_id.as_deref(),
                hf.model_label.as_deref()
            ),
            ("alice", None, None)
        );
        let sf = project_commit_v2_facts(&sample_v2(
            CommitOrigin::Import {},
            CommitActor::System {
                id: "d6-integrator".into(),
            },
            "s",
        ));
        assert_eq!(
            (
                sf.agent_id.as_str(),
                sf.attributed,
                sf.execution_id.as_deref()
            ),
            ("d6-integrator", ProvAttributionSource::Imported, None)
        );
    }

    #[test]
    fn commit_v2_spoof_d6_workspace_and_main_landing_contract() {
        // 2. Spoofed trailers in message are ignored; D6Workspace commit_v2 projects deterministically from CAS.
        let spoofed = sample_v2(
            CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Checkpoint,
            },
            agent_actor("real-agent", "real-exec", "real-model", "real-preset"),
            "spawn checkpoint fake-exec\n\nSpawn-Task: 999999\nSpawn-Head: deadbeef\n",
        );
        let ch = project_commit_v2_change(
            "git:/repo",
            &spawn_cas::sha256_of(b"fake"),
            &spoofed,
            1,
            None,
            None,
        );
        assert_eq!(
            (ch.agent_id.as_str(), ch.execution_id.as_deref(), ch.task_id),
            ("real-agent", Some("real-exec"), Some(321))
        );

        let tmp = TempRoot::new("d6-e2e");
        let cas = Arc::new(CasMerkleStore::open(tmp.0.join("cas")).expect("cas"));
        let ws_store = D6Workspace::new(
            "proj-prov-v2",
            tmp.0.join("ws"),
            cas,
            Arc::new(InMemoryRefLedger::new()),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        );
        let branch = BranchName::new("prov_worker").expect("branch");
        ws_store.ensure_branch(&branch, None).expect("ensure");
        let ws = ws_store.mount(&branch).expect("mount");
        std::fs::write(PathBuf::from(ws.path()).join("work.rs"), "fn main() {}\n").expect("write");
        let intent = CommitIntent {
            origin: CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Submit,
            },
            task_id: Some(505),
            transcript_ref: Some("transcript://505".into()),
            message: "v2\n\nSpawn-Task: 9999\n".into(),
        };
        assert!(matches!(
            ws_store
                .commit_v2(
                    &ws,
                    &agent_actor("prov_worker", "exec-7", "claude-opus", "architect"),
                    &intent,
                    "d6:submit"
                )
                .expect("commit_v2"),
            Commit::Created(_)
        ));
        let head = ws_store
            .branch_snapshot(branch.as_str())
            .expect("snap")
            .expect("some");
        let CommitObject::V2(v2) = Store::open(tmp.0.join("cas"))
            .expect("raw")
            .get_commit_object(&head.id)
            .expect("v2")
        else {
            panic!("expected V2")
        };
        let p1 = project_commit_v2_change("d6:proj-prov-v2", &head.id, &v2, 1, None, None);
        assert_eq!(
            p1,
            project_commit_v2_change("d6:proj-prov-v2", &head.id, &v2, 1, None, None)
        );
        assert_eq!(
            (p1.kind, p1.boundary, p1.task_id, p1.preset_id.as_deref()),
            (
                ProvChangeKind::Edit,
                ProvBoundary::Submit,
                Some(505),
                Some("architect")
            )
        );
    }

    #[test]
    fn main_landing_task_v2_priority_contract() {
        // 3. main_landing_task prefers V2 Land over trailers and rejects non-Land V2.
        let actor = agent_actor("agent_c", "exec-3", "claude-opus", "architect");
        let mk = |origin, tid| {
            let mut c = sample_v2(origin, actor.clone(), "m\n\nSpawn-Task: 99999\n");
            c.intent.task_id = tid;
            c
        };
        let mut v2_map = HashMap::new();
        let (o1, o2, o3, o4) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        );
        v2_map.insert(
            o1.clone(),
            (
                spawn_cas::sha256_of(b"1"),
                mk(CommitOrigin::Land {}, Some(3)),
            ),
        );
        v2_map.insert(
            o2.clone(),
            (spawn_cas::sha256_of(b"2"), mk(CommitOrigin::Land {}, None)),
        );
        v2_map.insert(
            o3.clone(),
            (
                spawn_cas::sha256_of(b"3"),
                mk(CommitOrigin::Import {}, Some(7)),
            ),
        );
        assert_eq!(main_landing_task(&v2_map, &o1, Some(99999)), Some(3));
        assert_eq!(main_landing_task(&v2_map, &o1, None), Some(3));
        assert_eq!(main_landing_task(&v2_map, &o2, Some(99999)), None);
        assert_eq!(main_landing_task(&v2_map, &o3, Some(99999)), None);
        assert_eq!(main_landing_task(&v2_map, &o4, Some(42)), Some(42));
    }

    struct PgLedger<'a>(&'a PostgresStore);
    fn pg_snap(r: SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
        Ok(LedgerSnapshot {
            id: CasDigest::parse(&r.id)?,
            git_oid: GitOid::parse_hex(&r.git_oid)?,
            tree: CasDigest::parse(&r.tree)?,
            parents: r
                .parents
                .iter()
                .map(|p| CasDigest::parse(p))
                .collect::<Result<_, _>>()?,
            project: r.project,
            created_at_ms: r.created_at_ms,
        })
    }
    fn le(e: impl std::fmt::Display) -> D6StoreError {
        D6StoreError::Ledger(e.to_string())
    }
    impl spawn_host::RefLedger for PgLedger<'_> {
        fn record_snapshot(
            &self,
            id: &CasDigest,
            oid: &GitOid,
            tree: &CasDigest,
            parents: &[CasDigest],
            project: &str,
            ms: i64,
        ) -> Result<CasDigest, D6StoreError> {
            let ps: Vec<_> = parents.iter().map(CasDigest::to_string).collect();
            Ok(CasDigest::parse(
                &self
                    .0
                    .record_snapshot(
                        &id.to_string(),
                        &oid.to_hex(),
                        &tree.to_string(),
                        &ps,
                        project,
                        ms,
                    )
                    .map_err(le)?,
            )?)
        }
        fn get_snapshot(&self, id: &CasDigest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.0
                .get_snapshot(&id.to_string())
                .map_err(le)?
                .map(pg_snap)
                .transpose()
        }
        fn get_snapshot_by_oid(
            &self,
            oid: &GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.0
                .get_snapshot_by_oid(&oid.to_hex())
                .map_err(le)?
                .map(pg_snap)
                .transpose()
        }
        fn snapshots_by_ids(
            &self,
            ids: &[CasDigest],
        ) -> Result<HashMap<CasDigest, LedgerSnapshot>, D6StoreError> {
            let s: Vec<_> = ids.iter().map(CasDigest::to_string).collect();
            self.0
                .snapshots_by_ids(&s)
                .map_err(le)?
                .into_iter()
                .map(|r| Ok((CasDigest::parse(&r.id)?, pg_snap(r)?)))
                .collect()
        }
        fn snapshot_reaches(
            &self,
            roots: &[CasDigest],
            target: &CasDigest,
        ) -> Result<bool, D6StoreError> {
            let s: Vec<_> = roots.iter().map(CasDigest::to_string).collect();
            self.0.snapshot_reaches(&s, &target.to_string()).map_err(le)
        }
        fn reachable_snapshots(
            &self,
            roots: &[CasDigest],
        ) -> Result<HashSet<CasDigest>, D6StoreError> {
            let s: Vec<_> = roots.iter().map(CasDigest::to_string).collect();
            self.0
                .reachable_snapshots(&s)
                .map_err(le)?
                .into_iter()
                .map(|id| CasDigest::parse(&id).map_err(le))
                .collect()
        }
        fn reachable_snapshot_rows(
            &self,
            roots: &[CasDigest],
        ) -> Result<HashMap<CasDigest, LedgerSnapshot>, D6StoreError> {
            let s: Vec<_> = roots.iter().map(CasDigest::to_string).collect();
            self.0
                .reachable_snapshot_rows(&s)
                .map_err(le)?
                .into_iter()
                .map(|r| Ok((CasDigest::parse(&r.id)?, pg_snap(r)?)))
                .collect()
        }
        fn cas_ref(
            &self,
            proj: &str,
            name: &str,
            kind: D6RefKind,
            exp: Option<&CasDigest>,
            new: &CasDigest,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            let rk = match kind {
                D6RefKind::Main => RefKind::Main,
                D6RefKind::Branch => RefKind::Branch,
                D6RefKind::Wip => RefKind::Wip,
                D6RefKind::Tag => RefKind::Tag,
            };
            let prev = exp.map(CasDigest::to_string);
            u64::try_from(
                self.0
                    .cas_ref(proj, name, rk, prev.as_deref(), &new.to_string(), reason)
                    .map_err(le)?,
            )
            .map_err(|_| le("neg"))
        }
        fn land_main_ref(
            &self,
            p: &str,
            n: &str,
            exp: Option<&CasDigest>,
            new: &CasDigest,
            tid: Option<i64>,
            r: &str,
        ) -> Result<u64, D6StoreError> {
            let e = exp.map(CasDigest::to_string);
            u64::try_from(
                self.0
                    .land_main_ref(p, n, e.as_deref(), &new.to_string(), tid, r)
                    .map_err(le)?,
            )
            .map_err(|_| le("neg"))
        }
        fn list_refs(&self, p: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            self.0
                .list_refs(p)
                .map_err(le)?
                .into_iter()
                .map(|r| {
                    Ok(LedgerRef {
                        project: r.project,
                        name: r.name,
                        kind: match r.kind {
                            RefKind::Main => D6RefKind::Main,
                            RefKind::Branch => D6RefKind::Branch,
                            RefKind::Wip => D6RefKind::Wip,
                            RefKind::Tag => D6RefKind::Tag,
                        },
                        snapshot: CasDigest::parse(&r.snapshot)?,
                        updated_at_ms: r.updated_at_ms,
                    })
                })
                .collect()
        }
        fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
            self.0.list_d6_projects().map_err(le)
        }
        fn retire_project_refs(&self, p: &str, r: &str) -> Result<usize, D6StoreError> {
            usize::try_from(self.0.retire_project_refs(p, r).map_err(le)?).map_err(|_| le("neg"))
        }
    }

    struct V2Fx {
        _tmp: TempRoot,
        schema: spawn_postgres::testing::TestSchema,
        store: PostgresStore,
        root: PathBuf,
        cas_dir: PathBuf,
        mirror_dir: PathBuf,
        domain: String,
        mission: i64,
        base_tree: CasDigest,
        task_11: i64,
        task_12: i64,
        land_12: PublishedSnapshot,
    }

    fn owner_pg(s: &spawn_postgres::testing::TestSchema) -> postgres::Client {
        let mut c = postgres::Client::connect(s.url(), postgres::NoTls).expect("pg");
        c.batch_execute(&format!("set search_path to {}", s.name()))
            .expect("sp");
        c
    }

    fn upsert_file(cas: &CasMerkleStore, base: &CasDigest, name: &[u8], body: &[u8]) -> CasDigest {
        let (blob, sz) = cas.put_bytes_blob(body).expect("blob");
        cas.apply_mutations(
            base,
            &[spawn_cas::TreeMutation::Upsert {
                path: vec![name.to_vec()],
                kind: spawn_cas::TreeEntryKind::File,
                id: blob.as_bytes(),
                size: sz,
            }],
        )
        .expect("tree")
    }

    struct LandSpec<'a> {
        ms: i64,
        actor: &'a CommitActor,
        task: i64,
        msg: String,
        reason: &'a str,
    }

    fn publish_land(
        cas: &CasMerkleStore,
        store: &PostgresStore,
        ledger: &PgLedger<'_>,
        prev: &PublishedSnapshot,
        extra_parent: Option<&PublishedSnapshot>,
        tree: &CasDigest,
        spec: LandSpec<'_>,
    ) -> PublishedSnapshot {
        let intent = CommitIntent {
            origin: CommitOrigin::Land {},
            task_id: Some(spec.task),
            transcript_ref: Some(format!("transcript://{}", spec.task)),
            message: spec.msg,
        };
        let mut parents = vec![prev.snapshot.clone()];
        let mut git_parents = vec![prev.git_oid];
        if let Some(ep) = extra_parent {
            parents.push(ep.snapshot.clone());
            git_parents.push(ep.git_oid);
        }
        let v2 = CommitV2 {
            tree: tree.clone(),
            parents: parents.clone(),
            at_ms: spec.ms,
            actor: spec.actor.clone(),
            intent: intent.clone(),
            git_compat_body: None,
        };
        let oid = cas
            .project_commit_object_oid(&CommitObject::V2(v2), &git_parents)
            .expect("oid");
        store.task_delivered(spec.task, 1).expect("del");
        assert!(store.task_reported(spec.task, "done").expect("rep"));
        store.integrator_record(&json!({"type":"task.gated","id":spec.task,"revision":0,"verdict":"accepted","base":prev.git_oid.to_hex(),"candidate":oid.to_hex(),"project":"proj-v2"})).expect("gate");
        cas.publish_commit_v2(
            ledger,
            &spawn_host::cas_merkle::PublishCommitV2Request {
                project: "proj-v2",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: Some(&prev.snapshot),
                tree,
                parents: &parents,
                created_at_ms: spec.ms,
                actor: spec.actor,
                intent: &intent,
                git_compat_body: None,
                reason: spec.reason,
                landing_task_id: Some(spec.task),
            },
        )
        .expect("pub")
    }

    fn seed_oversized_and_decoy(
        root: &Path,
        schema: &spawn_postgres::testing::TestSchema,
        store: &PostgresStore,
        mission: i64,
        task_12: i64,
    ) {
        let agent_b = store
            .prov_task_facts(&[task_12])
            .expect("f")
            .remove(&task_12)
            .expect("t12")
            .agent_id;
        let payload = b"oversized payload\n";
        let digest = format!(
            "sha256:{}",
            spawn_cas::sha256_reader(&mut &payload[..])
                .expect("h")
                .hex()
        );
        std::fs::create_dir_all(root.join(".oversized")).expect("mk");
        std::fs::write(
            root.join(".oversized").join(&agent_b),
            format!("untold\0{} {digest}\0model.bin\0", payload.len()),
        )
        .expect("w");
        std::fs::write(
            root.join(".oversized/agent_decoy"),
            format!("untold\0{} {digest}\0decoy.bin\0", payload.len()),
        )
        .expect("w");
        owner_pg(schema).execute(
            "insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms)
             overriding system value values (99999, $1, 'ephemeral', 'agent_decoy', 'session_decoy', 'decoy', 'human', 1000, 1000)",
            &[&mission],
        ).expect("decoy");
    }

    fn seed_v2_fx(tag: &str, cas_rel: &[&str]) -> V2Fx {
        let tmp = TempRoot::new(tag);
        let root = tmp.0.clone();
        let cas_dir = cas_rel.iter().fold(root.clone(), |a, p| a.join(p));
        let cas = CasMerkleStore::open(&cas_dir).expect("cas");
        let mirror_dir = root.join(".sources/proj-v2.git");
        let source = "/srv/proj-v2.git";
        let schema = spawn_postgres::testing::TestSchema::new("prov_v2_r2");
        let store = schema.store();
        let ledger = PgLedger(&store);
        let mission = store
            .mission_add("D6 V2 E2E", &json!([source]), "human")
            .expect("m");
        store
            .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
            .expect("cfg");
        let base_tree = upsert_file(&cas, &empty_tree_digest(), b"a.rs", b"one\n");
        let base = publish_bootstrap(&cas, &ledger, &base_tree);
        let task_11 = store
            .task_assign(mission, "ephemeral", "worker_a", "first", "default")
            .expect("t11");
        let t1_tree = upsert_file(&cas, &base_tree, b"a.rs", b"one\nbad\n");
        let actor_a = agent_actor("agent_a", "exec-11", "claude-sonnet", "worker");
        let p1 = publish_land(
            &cas,
            &store,
            &ledger,
            &base,
            None,
            &t1_tree,
            LandSpec {
                ms: 1_700_000_001_000,
                actor: &actor_a,
                task: task_11,
                msg: format!("land {task_11}\n"),
                reason: "land-11",
            },
        );
        let task_12 = store
            .task_assign(
                mission,
                "ephemeral",
                "worker_b",
                &format!("Undo {task_11}\n\nfixes: task {task_11}"),
                "default",
            )
            .expect("t12");
        let actor_b = agent_actor("agent_b", "exec-12", "claude-opus", "architect");
        let p2 = publish_land(
            &cas,
            &store,
            &ledger,
            &p1,
            None,
            &base_tree,
            LandSpec {
                ms: 1_700_000_002_000,
                actor: &actor_b,
                task: task_12,
                msg: format!("land\n\nreverts: task {task_11}\n\nSpawn-Task: 99999\n"),
                reason: "land-12",
            },
        );
        seed_oversized_and_decoy(&root, &schema, &store, mission, task_12);
        spawn_host::GitBorderAdapter::new()
            .export_project(&cas, &ledger, "proj-v2", &mirror_dir)
            .expect("export");
        V2Fx {
            _tmp: tmp,
            schema,
            store,
            root,
            cas_dir,
            mirror_dir,
            domain: domain_of(source),
            mission,
            base_tree,
            task_11,
            task_12,
            land_12: p2,
        }
    }

    fn publish_bootstrap(
        cas: &CasMerkleStore,
        ledger: &PgLedger<'_>,
        base_tree: &CasDigest,
    ) -> PublishedSnapshot {
        let base_actor = CommitActor::System {
            id: "d6-bootstrap".into(),
        };
        let base_intent = CommitIntent {
            origin: CommitOrigin::Import {},
            task_id: None,
            transcript_ref: None,
            message: "Initial import".into(),
        };
        cas.publish_commit_v2(
            ledger,
            &spawn_host::cas_merkle::PublishCommitV2Request {
                project: "proj-v2",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: None,
                tree: base_tree,
                parents: &[],
                created_at_ms: 1_700_000_000_000,
                actor: &base_actor,
                intent: &base_intent,
                git_compat_body: None,
                reason: "bootstrap",
                landing_task_id: None,
            },
        )
        .expect("base")
    }

    #[test]
    fn index_with_v2_e2e_supersedes_oversized_override_and_v1_merge_matrix() {
        // 1. Default `.d6/cas`: forged trailer ignored for facts, supersedes, and oversized.
        let fx = seed_v2_fx("v2-e2e", &[".d6", "cas"]);
        let mut repo = Repo::open(&fx.mirror_dir.to_string_lossy()).expect("open");
        let s = index_with(&fx.store, &mut repo, &fx.domain, Some(&fx.root)).expect("index_with");
        assert_eq!((s.imports, s.lands), (1, 2));
        let mut pg = owner_pg(&fx.schema);
        let lands = pg.query("select id, task_id, agent_id, model_label, preset_id, transcript_ref from prov_changes where domain=$1 and kind='land' order by id", &[&fx.domain]).expect("q");
        let (l1_id, l2_id): (i64, i64) = (lands[0].get(0), lands[1].get(0));
        assert_eq!(
            (
                lands[1].get::<_, Option<i64>>(1),
                lands[1].get::<_, String>(2).as_str(),
                lands[1].get::<_, Option<String>>(3).as_deref(),
                lands[1].get::<_, Option<String>>(4).as_deref()
            ),
            (
                Some(fx.task_12),
                "agent_b",
                Some("claude-opus"),
                Some("architect")
            )
        );
        let sup = pg
            .query(
                "select dst, detail from prov_edges where src=$1 and kind='supersedes'",
                &[&l2_id],
            )
            .expect("sup");
        let first_change_id: String = pg
            .query_one("select change_id from prov_changes where id=$1", &[&l1_id])
            .expect("cid")
            .get(0);
        assert_eq!(
            (
                sup.len(),
                sup[0].get::<_, String>(0),
                sup[0].get::<_, serde_json::Value>(1)["target_task"].clone()
            ),
            (1, first_change_id, json!(fx.task_11))
        );
        let ents = fx.store.prov_entries_of(&[l2_id]).expect("ents");
        assert!(
            ents.iter()
                .any(|e| e.path == "model.bin" && e.after.is_some())
                && !ents.iter().any(|e| e.path == "decoy.bin")
        );

        // 2. Explicit `D6RuntimeConfig` cas_dir override outside root.
        let fx_ov = seed_v2_fx("v2-override", &["external-cas"]);
        let cfg = crate::config::D6RuntimeConfig::parse(
            Some(&fx_ov.cas_dir.to_string_lossy()),
            None,
            None,
        )
        .expect("cfg");
        let mut r_ov = Repo::open(&fx_ov.mirror_dir.to_string_lossy()).expect("open");
        assert_eq!(
            index_with_d6_config(
                &fx_ov.store,
                &mut r_ov,
                &fx_ov.domain,
                Some(&fx_ov.root),
                &cfg,
                crate::config::WorkspaceBackend::D6
            )
            .expect("ov")
            .lands,
            2
        );
        assert_eq!(
            fx_ov
                .store
                .prov_changes_for_task(fx_ov.task_12)
                .expect("ch")[0]
                .agent_id,
            "agent_b"
        );
    }

    #[test]
    fn index_with_v2_merge_v1_checkpoint_contract() {
        // 3. V2 land merging V1 branch checkpoint preserves `includes` edge + `exec_zzprobe` and rejects forged task 99999.
        let fx_m = seed_v2_fx("v2-merge-v1", &[".d6", "cas"]);
        let cas = CasMerkleStore::open(&fx_m.cas_dir).expect("cas");
        let ledger = PgLedger(&fx_m.store);
        let t3 = fx_m
            .store
            .task_assign(fx_m.mission, "ephemeral", "worker_c", "third", "default")
            .expect("t3");
        let ac = fx_m
            .store
            .prov_task_facts(&[t3])
            .expect("f")
            .remove(&t3)
            .expect("t3")
            .agent_id;
        let ckpt_tree = upsert_file(&cas, &fx_m.base_tree, b"c.rs", b"v1 ckpt\n");
        let ckpt = cas.publish_snapshot(&ledger, &spawn_host::cas_merkle::PublishRequest {
            project: "proj-v2", ref_name: &format!("spawn/{ac}"), kind: D6RefKind::Branch, expected_ref: None,
            tree: &ckpt_tree, parents: std::slice::from_ref(&fx_m.land_12.snapshot),
            commit_body: b"author w <w@s> 1700000003 +0000\ncommitter w <w@s> 1700000003 +0000\n\nspawn checkpoint exec_zzprobe\n",
            created_at_ms: 1_700_000_003_000, reason: "v1-ckpt", landing_task_id: None,
        }).expect("ckpt");
        let actor_c = agent_actor(&ac, "exec-13", "claude-opus", "architect");
        publish_land(
            &cas,
            &fx_m.store,
            &ledger,
            &fx_m.land_12,
            Some(&ckpt),
            &ckpt_tree,
            LandSpec {
                ms: 1_700_000_004_000,
                actor: &actor_c,
                task: t3,
                msg: "land 13\n\nSpawn-Task: 99999\n".into(),
                reason: "land-13",
            },
        );
        let mm = fx_m.root.join(".sources/proj-v2-merge.git");
        spawn_host::GitBorderAdapter::new()
            .export_project(&cas, &ledger, "proj-v2", &mm)
            .expect("exp");
        let mut rm = Repo::open(&mm.to_string_lossy()).expect("open");
        let sm = index_with(&fx_m.store, &mut rm, &fx_m.domain, Some(&fx_m.root)).expect("idx");
        assert_eq!((sm.imports, sm.lands, sm.edits), (1, 3, 1));
        let mut pgm = owner_pg(&fx_m.schema);
        let edit = pgm.query_one("select change_id, task_id, agent_id, execution_id from prov_changes where domain=$1 and kind='edit'", &[&fx_m.domain]).expect("edit");
        assert_eq!(
            (
                edit.get::<_, String>(0),
                edit.get::<_, Option<i64>>(1),
                edit.get::<_, String>(2).as_str(),
                edit.get::<_, Option<String>>(3).as_deref()
            ),
            (
                change_id(&fx_m.domain, &edit_task_key(t3)),
                Some(t3),
                ac.as_str(),
                Some("exec_zzprobe")
            )
        );
        let hijacked: i64 = pgm.query_one("select count(*) from prov_changes where domain=$1 and (task_id=99999 or agent_id='agent_decoy')", &[&fx_m.domain]).expect("h").get(0);
        assert_eq!(hijacked, 0);
        let inc: String = pgm.query_one("select dst from prov_edges where kind='includes' and src=(select max(id) from prov_changes where domain=$1 and kind='land')", &[&fx_m.domain]).expect("inc").get(0);
        assert_eq!(inc, edit.get::<_, String>(0));
    }

    #[test]
    fn index_with_fail_closed_cas_errors_and_legacy_non_d6_trailers() {
        use std::os::unix::fs::PermissionsExt;

        // Fail-closed A: missing root -> D6 CAS unavailable.
        let fx_a = seed_v2_fx("v2-fail-missing", &[".d6", "cas"]);
        let mut ra = Repo::open(&fx_a.mirror_dir.to_string_lossy()).expect("open");
        assert!(
            index_with(&fx_a.store, &mut ra, &fx_a.domain, None)
                .expect_err("missing")
                .contains("D6 CAS is unavailable")
        );

        // Fail-closed B: missing `.spawn-cas` marker.
        let fx_b = seed_v2_fx("v2-fail-marker", &[".d6", "cas"]);
        std::fs::remove_file(fx_b.cas_dir.join(CAS_MARKER)).expect("rm");
        let mut rb = Repo::open(&fx_b.mirror_dir.to_string_lossy()).expect("open");
        assert!(
            index_with(&fx_b.store, &mut rb, &fx_b.domain, Some(&fx_b.root))
                .expect_err("marker")
                .contains(CAS_MARKER)
        );

        // Fail-closed C: corrupt V2 object bytes -> error & zero partial prov_changes writes.
        let fx_c = seed_v2_fx("v2-fail-obj", &[".d6", "cas"]);
        let obj = Store::open(&fx_c.cas_dir)
            .expect("cas")
            .object_path(&fx_c.land_12.snapshot);
        std::fs::set_permissions(&obj, std::fs::Permissions::from_mode(0o600)).expect("rw");
        std::fs::write(&obj, b"corrupt-v2-bytes").expect("corrupt");
        std::fs::set_permissions(&obj, std::fs::Permissions::from_mode(0o444)).expect("ro");
        let mut rc = Repo::open(&fx_c.mirror_dir.to_string_lossy()).expect("open");
        assert!(
            index_with(&fx_c.store, &mut rc, &fx_c.domain, Some(&fx_c.root))
                .expect_err("corrupt")
                .contains("read D6 commit object")
        );
        let count: i64 = owner_pg(&fx_c.schema)
            .query_one(
                "select count(*) from prov_changes where domain=$1",
                &[&fx_c.domain],
            )
            .expect("cnt")
            .get(0);
        assert_eq!(count, 0);
    }

    #[test]
    fn index_with_legacy_non_d6_trailers_contract() {
        // Legacy non-D6 repo without `.d6/cas` still indexes via git trailers.
        let tmp = TempRoot::new("legacy-non-d6");
        let (mirror, work) = (tmp.0.join(".sources/legacy.git"), tmp.0.join("work"));
        std::fs::create_dir_all(mirror.parent().expect("p")).expect("mk");
        std::fs::create_dir_all(&work).expect("mk");
        let git = |dir: &Path, args: &[&str]| {
            let out = spawn_host::test_git_command()
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("f.rs"), "base\n").expect("w");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-qm", "Initial import"]);
        git(&work, &["checkout", "-q", "-b", "agent_legacy"]);
        std::fs::write(work.join("f.rs"), "updated\n").expect("w");
        git(&work, &["commit", "-qam", "spawn checkpoint exec_legacy"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-q", "main"]);
        let schema = spawn_postgres::testing::TestSchema::new("prov_legacy_r2");
        let store = schema.store();
        let mission = store
            .mission_add("Legacy", &json!(["/srv/legacy.git"]), "human")
            .expect("m");
        let task = store
            .task_assign(mission, "ephemeral", "agent_legacy", "brief", "default")
            .expect("t");
        git(
            &work,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                &format!("Task {task}\n\nSpawn-Task: {task}\nSpawn-Head: {head}\n"),
                "agent_legacy",
            ],
        );
        git(
            &tmp.0,
            &[
                "clone",
                "-q",
                "--bare",
                &work.to_string_lossy(),
                &mirror.to_string_lossy(),
            ],
        );
        let mut r_leg = Repo::open(&mirror.to_string_lossy()).expect("open");
        let sum = index_with(
            &store,
            &mut r_leg,
            &domain_of("/srv/legacy.git"),
            Some(&tmp.0),
        )
        .expect("legacy");
        assert_eq!(
            (sum.imports, sum.lands, tmp.0.join(".d6").exists()),
            (1, 1, false)
        );
        assert!(
            store
                .prov_changes_for_task(task)
                .expect("ch")
                .iter()
                .any(|c| c.kind == ProvChangeKind::Land)
        );
    }
}

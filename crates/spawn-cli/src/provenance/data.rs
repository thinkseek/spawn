//! Data-domain provenance: snapshotting non-Git directories into spawn-cas (`snapshot`, `refs`, `rollback`).

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_cas::{CasError, Digest, KEEP_SNAPSHOTS, Manifest, Store};
use spawn_postgres::PostgresStore;
use spawn_postgres::provenance::{
    ProvAttributionSource, ProvBoundary, ProvChangeInput, ProvChangeKind, ProvChangeRecord,
    ProvEdgeInput, ProvEdgeKind, ProvEntryClass, ProvEntryInput,
};

use super::index;

pub(crate) const DOMAIN_PREFIX: &str = "data:";
pub(crate) const ROOT_PATH: &str = ".";
const DEFAULT_CAS: &str = ".cas";
const TRANSCRIPT_DIRECTORIES: [&str; 3] = [
    ".transcripts",
    ".transcripts-progress",
    ".transcripts-sources",
];

pub(crate) fn domain_of(name: &str) -> String {
    format!("{DOMAIN_PREFIX}{name}")
}

pub(crate) fn change_id_of(name: &str) -> String {
    let domain = domain_of(name);
    index::change_id(&domain, &domain)
}

pub(crate) fn check_ref(name: &str) -> Result<(), String> {
    let b = name.as_bytes();
    let good = b
        .first()
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        && b.len() <= 128
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c));
    if !good {
        return Err(format!(
            "data ref {name:?}: not [A-Za-z0-9_][A-Za-z0-9._-]{{0,127}}"
        ));
    }
    if spawn_cas::is_hex64(&name.to_ascii_lowercase()) {
        return Err(format!(
            "{name:?} is an unprefixed digest, refused: name a ref, or write sha256:<hex>"
        ));
    }
    Ok(())
}

pub(crate) fn parse_digest(word: &str) -> Result<Digest, String> {
    if spawn_cas::is_hex64(&word.to_ascii_lowercase()) {
        return Err(format!(
            "{word} is an unprefixed digest, refused: write sha256:{}",
            word.to_ascii_lowercase()
        ));
    }
    Digest::parse(word).map_err(|e| e.to_string())
}

fn empty_snapshot() -> Digest {
    Manifest::default().digest()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn cas_dir(given: Option<&str>) -> Result<PathBuf, String> {
    given.map_or_else(
        || {
            crate::config::workspace_root_dir()
                .map(|r| r.join(DEFAULT_CAS))
                .ok_or_else(|| {
                    "--cas <dir> is required (SPAWN_WORKSPACE_ROOT is not set)".to_string()
                })
        },
        |d| Ok(PathBuf::from(d)),
    )
}

fn resolved(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let abs = std::env::current_dir().map_or_else(|_| path.to_path_buf(), |h| h.join(path));
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) if parent != abs => resolved(parent).join(name),
        _ => abs,
    }
}

fn is_transcript_name(name: &OsStr) -> bool {
    TRANSCRIPT_DIRECTORIES
        .iter()
        .any(|d| name.as_bytes() == d.as_bytes())
}

pub(crate) fn check_root(dir: &Path, cas: &Path) -> Result<PathBuf, String> {
    let root =
        std::fs::canonicalize(dir).map_err(|e| format!("data root {}: {e}", dir.display()))?;
    if !root.is_dir() {
        return Err(format!("data root {} is not a directory", root.display()));
    }
    let refuse = |why: String| Err(format!("refused: data root {}: {why}", root.display()));
    if root.components().any(|p| is_transcript_name(p.as_os_str())) {
        return refuse("it is inside a transcript archive".to_string());
    }
    if let Some(ws) = crate::config::workspace_root_dir().map(|w| resolved(&w)) {
        if root.starts_with(&ws) {
            return refuse(format!(
                "it is inside the workspace root {} (SPAWN_WORKSPACE_ROOT): keep data outside every workspace",
                ws.display()
            ));
        }
        if ws.starts_with(&root) {
            return refuse(format!(
                "it holds the workspace root {} (SPAWN_WORKSPACE_ROOT)",
                ws.display()
            ));
        }
    }
    if let Some(data_root) = crate::config::data_root_dir().map(|d| resolved(&d))
        && !root.starts_with(&data_root)
    {
        return refuse(format!(
            "it is outside SPAWN_DATA_ROOT ({})",
            data_root.display()
        ));
    }
    for above in root.ancestors() {
        for name in TRANSCRIPT_DIRECTORIES {
            if std::fs::symlink_metadata(above.join(name)).is_ok() {
                return refuse(if above == root {
                    format!(
                        "it holds a transcript directory ({name}): transcripts are never snapshotted"
                    )
                } else {
                    format!(
                        "it is inside a workspace root ({} holds {name})",
                        above.display()
                    )
                });
            }
        }
    }
    let cas_res = resolved(cas);
    if cas_res.starts_with(&root) {
        return refuse(format!("the store {} is inside it", cas_res.display()));
    }
    Ok(root)
}

fn check_no_transcripts(root: &Path, manifest: &Manifest) -> Result<(), String> {
    for entry in manifest.entries() {
        let mut parts = entry.path.split(|&b| b == b'/');
        parts.next_back();
        if let Some(part) = parts.find(|p| is_transcript_name(OsStr::from_bytes(p))) {
            return Err(format!(
                "refused: data root {}: it holds a transcript directory ({}): transcripts are never snapshotted",
                root.display(),
                String::from_utf8_lossy(part)
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Diff {
    pub(crate) path: Vec<u8>,
    pub(crate) before: Option<Digest>,
    pub(crate) after: Option<Digest>,
    pub(crate) size: Option<u64>,
}

pub(crate) fn diff(before: &Manifest, after: &Manifest) -> Vec<Diff> {
    let mut out = Vec::new();
    let (mut left, mut right) = (
        before.entries().iter().peekable(),
        after.entries().iter().peekable(),
    );
    loop {
        let ord = match (left.peek(), right.peek()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(old), Some(new)) => old.path.cmp(&new.path),
        };
        match ord {
            Ordering::Less => {
                let old = left.next().expect("peeked");
                out.push(Diff {
                    path: old.path.clone(),
                    before: Some(old.digest.clone()),
                    after: None,
                    size: None,
                });
            }
            Ordering::Greater => {
                let new = right.next().expect("peeked");
                out.push(Diff {
                    path: new.path.clone(),
                    before: None,
                    after: Some(new.digest.clone()),
                    size: new.size,
                });
            }
            Ordering::Equal => {
                let (old, new) = (left.next().expect("peeked"), right.next().expect("peeked"));
                if old.digest != new.digest {
                    out.push(Diff {
                        path: new.path.clone(),
                        before: Some(old.digest.clone()),
                        after: Some(new.digest.clone()),
                        size: new.size,
                    });
                }
            }
        }
    }
    out
}

pub(crate) fn entries(
    before: &Manifest,
    after: &Manifest,
    origin: Option<i64>,
) -> Vec<ProvEntryInput> {
    let diffs = diff(before, after);
    let to_entry = |d: Diff| ProvEntryInput {
        path: index::stored_path(&d.path),
        before: d.before.map(|x| x.to_string()),
        after: d.after.map(|x| x.to_string()),
        size: d.size.and_then(|s| i64::try_from(s).ok()),
        class: ProvEntryClass::Content,
        origin,
    };
    if diffs.len() <= index::FOLD_OVER {
        return diffs.into_iter().map(to_entry).collect();
    }
    let (mut out, mut dirs) = (Vec::new(), BTreeSet::new());
    for d in diffs {
        match d.path.iter().position(|&b| b == b'/') {
            Some(at) => {
                dirs.insert(d.path[..at].to_vec());
            }
            None => out.push(to_entry(d)),
        }
    }
    if out.len() + dirs.len() > index::FOLD_OVER {
        let whole = |m: &Manifest| (!m.is_empty()).then(|| m.digest().to_string());
        return vec![ProvEntryInput {
            path: ROOT_PATH.to_string(),
            before: whole(before),
            after: whole(after),
            size: None,
            class: ProvEntryClass::Tree,
            origin,
        }];
    }
    for dir in dirs {
        let sub = |m: &Manifest| {
            let s = m.subtree(&dir);
            (!s.is_empty()).then(|| s.digest().to_string())
        };
        out.push(ProvEntryInput {
            path: index::stored_path(&dir),
            before: sub(before),
            after: sub(after),
            size: None,
            class: ProvEntryClass::Tree,
            origin,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SnapshotArgs {
    pub(crate) dir: String,
    pub(crate) name: String,
    pub(crate) cas: Option<String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) code: Vec<String>,
    pub(crate) config: Vec<String>,
    pub(crate) task: Option<i64>,
    pub(crate) digest_only: bool,
}

pub(crate) fn snapshot_args(rest: &[String]) -> Result<SnapshotArgs, String> {
    let (mut args, mut dir, mut name, mut words) =
        (SnapshotArgs::default(), None, None, rest.iter());
    while let Some(word) = words.next() {
        if word == "--digest-only" {
            args.digest_only = true;
            continue;
        }
        let Some(flag) = word.strip_prefix("--") else {
            if dir.replace(word.clone()).is_some() {
                return Err(format!("snapshot takes one directory, found {word} too"));
            }
            continue;
        };
        let value = words
            .next()
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("--{flag} needs a value"))?
            .clone();
        match flag {
            "ref" => {
                if name.replace(value).is_some() {
                    return Err("--ref is given once".to_string());
                }
            }
            "cas" => args.cas = Some(value),
            "input" => args.inputs.push(value),
            "code" => args.code.push(value),
            "config" => args.config.push(value),
            "task" => args.task = Some(value.parse().map_err(|_| format!("bad task {value}"))?),
            _ => return Err(format!("unknown flag --{flag}\n{}", super::USAGE)),
        }
    }
    args.dir = dir.ok_or_else(|| format!("snapshot needs a directory\n{}", super::USAGE))?;
    args.name = name.ok_or_else(|| "--ref <name> is required".to_string())?;
    Ok(args)
}

fn data_change(
    store: &PostgresStore,
    name: &str,
    change_id: String,
    rev: i32,
    kind: ProvChangeKind,
    task: Option<i64>,
    (base, result): (String, String),
) -> Result<ProvChangeInput, String> {
    let (agent_id, task_id, preset_id, model_label, attributed) = if let Some(tid) = task {
        let facts = store.prov_task_facts(&[tid]).map_err(|e| e.to_string())?;
        let f = facts
            .get(&tid)
            .ok_or_else(|| format!("task {tid} is unknown"))?;
        (
            f.agent_id.clone(),
            Some(tid),
            f.preset_id.clone(),
            f.model_label.clone(),
            ProvAttributionSource::Inferred,
        )
    } else if kind == ProvChangeKind::Import {
        (
            index::IMPORTED_AGENT.to_string(),
            None,
            None,
            None,
            ProvAttributionSource::Imported,
        )
    } else {
        (
            index::UNKNOWN_AGENT.to_string(),
            None,
            None,
            None,
            ProvAttributionSource::Inferred,
        )
    };
    Ok(ProvChangeInput {
        change_id,
        rev,
        kind,
        domain: domain_of(name),
        agent_id,
        execution_id: None,
        task_id,
        preset_id,
        model_label,
        transcript_ref: None,
        attributed,
        base,
        result,
        boundary: ProvBoundary::Job,
        at_ms: now_ms(),
    })
}

fn used_edges(store: &PostgresStore, args: &SnapshotArgs) -> Result<Vec<ProvEdgeInput>, String> {
    let mut edges: Vec<ProvEdgeInput> = Vec::new();
    let mut push = |dst: String, detail: Value| {
        if !edges.iter().any(|e| e.dst == dst) {
            edges.push(ProvEdgeInput {
                kind: ProvEdgeKind::Used,
                dst,
                detail,
                at_ms: None,
            });
        }
    };
    for input in &args.inputs {
        if input.contains(':') {
            push(parse_digest(input)?.to_string(), json!({"flag": "input"}));
            continue;
        }
        check_ref(input)?;
        let head = store
            .prov_head(&domain_of(input))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("--input {input}: data:{input} has no snapshot"))?;
        push(
            head.result,
            json!({"flag": "input", "ref": input, "change_id": head.change_id, "rev": head.rev}),
        );
    }
    for code in &args.code {
        let commit = code
            .strip_prefix("git1:")
            .unwrap_or(code)
            .to_ascii_lowercase();
        if !commit.bytes().all(|b| b.is_ascii_hexdigit())
            || !(commit.len() == 40 || commit.len() == 64)
        {
            return Err(format!("--code {code}: not a full commit id"));
        }
        push(index::git1(&commit), json!({"flag": "code"}));
    }
    for config in &args.config {
        let bytes = std::fs::read(config).map_err(|e| format!("--config {config}: {e}"))?;
        push(
            spawn_cas::sha256_of(&bytes).to_string(),
            json!({"flag": "config", "path": resolved(Path::new(config)).display().to_string()}),
        );
    }
    Ok(edges)
}

fn newest_results(changes: &[ProvChangeRecord]) -> Vec<Digest> {
    let mut out = Vec::new();
    for c in changes {
        if let Ok(d) = Digest::parse(&c.result)
            && !out.contains(&d)
        {
            out.push(d);
        }
    }
    out
}

fn manifest_of(cas: &Store, name: &str, snapshot: &Digest) -> Result<Manifest, String> {
    if *snapshot == empty_snapshot() {
        return Ok(Manifest::default());
    }
    cas.snapshot_manifest(snapshot).map_err(|e| {
        if e.is_not_found() {
            format!(
                "the manifest of {snapshot} (data:{name}) is not in {}: name the --cas that holds the ref's snapshots",
                cas.root().display()
            )
        } else {
            e.to_string()
        }
    })
}

fn record_snapshot(
    store: &PostgresStore,
    cas: &Store,
    args: &SnapshotArgs,
    head: Option<&ProvChangeRecord>,
    snapshot: &Digest,
    manifest: &Manifest,
    edges: &[ProvEdgeInput],
) -> Result<(i32, ProvChangeKind, usize, bool), String> {
    let base = match head {
        Some(h) => parse_digest(&h.result)?,
        None => empty_snapshot(),
    };
    let rows = entries(&manifest_of(cas, &args.name, &base)?, manifest, None);
    let kind = if args.inputs.is_empty() {
        ProvChangeKind::Import
    } else {
        ProvChangeKind::Derive
    };
    let change = data_change(
        store,
        &args.name,
        change_id_of(&args.name),
        head.map_or(1, |h| h.rev + 1),
        kind,
        args.task,
        (base.to_string(), snapshot.to_string()),
    )?;
    store
        .record_change(&change, &rows, edges)
        .map_err(|e| e.to_string())?;
    Ok((
        change.rev,
        kind,
        rows.len(),
        rows.iter().any(|r| r.class == ProvEntryClass::Tree),
    ))
}

pub(crate) fn snapshot(store: &PostgresStore, args: &SnapshotArgs) -> Result<Value, String> {
    check_ref(&args.name)?;
    let cas_path = cas_dir(args.cas.as_deref())?;
    let root = check_root(Path::new(&args.dir), &cas_path)?;
    let edges = used_edges(store, args)?;
    let manifest = Manifest::build(&root).map_err(|e| match e {
        CasError::SymlinkEscape { .. } => format!("refused: data root {}: {e}", root.display()),
        other => other.to_string(),
    })?;
    check_no_transcripts(&root, &manifest)?;
    let cas = Store::open(&cas_path).map_err(|e| e.to_string())?;
    let snapshot = cas
        .put_snapshot(&root, &manifest, args.digest_only)
        .map_err(|e| {
            if e.is_mismatch() {
                format!(
                    "{}: a file changed while it was read; snapshot again",
                    root.display()
                )
            } else {
                e.to_string()
            }
        })?;
    let domain = domain_of(&args.name);
    let mut changes = store
        .prov_domain_changes(&domain)
        .map_err(|e| e.to_string())?;
    let head = changes.first().cloned();
    let mut recorded = None;
    if head.as_ref().map(|h| h.result.as_str()) != Some(snapshot.to_string().as_str()) {
        recorded = Some(record_snapshot(
            store,
            &cas,
            args,
            head.as_ref(),
            &snapshot,
            &manifest,
            &edges,
        )?);
        changes = store
            .prov_domain_changes(&domain)
            .map_err(|e| e.to_string())?;
    }
    let kept = cas
        .keep_snapshots(&args.name, &newest_results(&changes))
        .map_err(|e| e.to_string())?;
    if !args.digest_only
        && !cas
            .snapshot_missing(&snapshot)
            .map_err(|e| e.to_string())?
            .is_empty()
    {
        cas.put_snapshot(&root, &manifest, false)
            .map_err(|e| e.to_string())?;
    }
    let digests = |list: &[Digest]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    Ok(json!({
        "ref": args.name, "domain": domain, "change_id": change_id_of(&args.name),
        "snapshot": snapshot.to_string(), "files": manifest.len(), "bytes": manifest.bytes(),
        "digest_only": args.digest_only, "recorded": recorded.is_some(),
        "rev": recorded.map(|(rev, ..)| rev).or_else(|| head.as_ref().map(|h| h.rev)),
        "kind": recorded.map(|(_, kind, ..)| kind.as_str()),
        "entries": recorded.map_or(0, |(_, _, rows, _)| rows),
        "folded": recorded.is_some_and(|(.., folded)| folded),
        "used": edges.iter().map(|e| json!({"dst": e.dst, "detail": e.detail})).collect::<Vec<_>>(),
        "kept": digests(&kept.kept), "dropped": digests(&kept.dropped),
    }))
}

pub(crate) fn refs(store: &PostgresStore, cas: Option<&Store>) -> Result<Value, String> {
    let mut out = Vec::new();
    for h in store.prov_heads(DOMAIN_PREFIX).map_err(|e| e.to_string())? {
        let name = h
            .head
            .domain
            .strip_prefix(DOMAIN_PREFIX)
            .unwrap_or_default()
            .to_string();
        let kept = match cas {
            Some(c) if check_ref(&name).is_ok() => Some(
                c.kept_snapshots(&name)
                    .map_err(|e| e.to_string())?
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        };
        out.push(json!({
            "ref": name, "domain": h.head.domain, "change_id": h.head.change_id,
            "head": h.head.result, "rev": h.head.rev, "kind": h.head.kind.as_str(),
            "at_ms": h.head.at_ms, "revisions": h.revisions, "kept": kept,
        }));
    }
    Ok(json!({ "refs": out }))
}

struct Rollback {
    name: String,
    head: ProvChangeRecord,
    target: Digest,
    origin: ProvChangeRecord,
    refused: Option<String>,
    rows: Vec<ProvEntryInput>,
    changes: Vec<ProvChangeRecord>,
}

fn prepare_rollback(
    store: &PostgresStore,
    cas: &Store,
    name: &str,
    word: &str,
) -> Result<Option<Rollback>, String> {
    check_ref(name)?;
    let target = parse_digest(word)?;
    let domain = domain_of(name);
    let changes = store
        .prov_domain_changes(&domain)
        .map_err(|e| e.to_string())?;
    let head = changes
        .first()
        .cloned()
        .ok_or_else(|| format!("{domain} has no snapshot"))?;
    let origin = changes
        .iter()
        .find(|c| c.result == target.to_string())
        .cloned()
        .ok_or_else(|| format!("{target} was never a snapshot of {domain}"))?;
    if head.result == target.to_string() {
        return Ok(None);
    }
    let kept = cas.kept_snapshots(name).map_err(|e| e.to_string())?;
    let refused = if kept.contains(&target) {
        match cas.snapshot_missing(&target) {
            Ok(m) if m.is_empty() => None,
            Ok(m) => Some(format!(
                "rollback refused: {} file(s) of {target} (data:{name} rev {}) are not in the store (a --digest-only snapshot never stored them). Nothing was recorded.",
                m.len(),
                origin.rev
            )),
            Err(e) if e.is_not_found() => Some(format!(
                "rollback refused: the manifest of {target} (data:{name}) is gone. Nothing was recorded."
            )),
            Err(e) => return Err(e.to_string()),
        }
    } else {
        Some(format!(
            "rollback refused: {target} (data:{name} rev {}) is no longer kept: only the {KEEP_SNAPSHOTS} newest snapshots of a ref keep their file bytes, and its are gone (its manifest is kept). Nothing was recorded.",
            origin.rev
        ))
    };
    let rows = if refused.is_none() {
        entries(
            &manifest_of(cas, name, &parse_digest(&head.result)?)?,
            &manifest_of(cas, name, &target)?,
            Some(origin.id),
        )
    } else {
        Vec::new()
    };
    Ok(Some(Rollback {
        name: name.to_string(),
        head,
        target,
        origin,
        refused,
        rows,
        changes,
    }))
}

pub(crate) fn rollback(
    store: &PostgresStore,
    cas: &Store,
    name: &str,
    word: &str,
    plan: bool,
    task: Option<i64>,
) -> Result<(i32, Value), String> {
    let Some(rb) = prepare_rollback(store, cas, name, word)? else {
        return Ok((
            0,
            json!({
                "ref": name, "domain": domain_of(name), "plan": plan, "recorded": false,
                "head": parse_digest(word)?.to_string(),
                "note": "the snapshot is the ref's head already: nothing to do",
            }),
        ));
    };
    let mut answer = json!({
        "ref": rb.name, "domain": domain_of(&rb.name), "change_id": rb.head.change_id,
        "from": rb.head.result, "from_rev": rb.head.rev,
        "to": rb.target.to_string(), "to_rev": rb.origin.rev,
        "rev": rb.head.rev + 1, "kind": ProvChangeKind::Revert.as_str(),
        "refused": rb.refused,
        "entries": rb.rows.iter().map(|r| json!({
            "path": r.path, "before": r.before, "after": r.after, "class": r.class.as_str(),
        })).collect::<Vec<_>>(),
    });
    if plan {
        answer["plan"] = json!("rollback");
        answer["writes"] = json!(
            "nothing: `spawn prov rollback <ref> <snapshot>` moves the head and records a revert revision; the directory itself is not touched"
        );
        return Ok((i32::from(rb.refused.is_some()), answer));
    }
    if let Some(refused) = &rb.refused {
        return Err(refused.clone());
    }
    let change = data_change(
        store,
        name,
        rb.head.change_id.clone(),
        rb.head.rev + 1,
        ProvChangeKind::Revert,
        task,
        (rb.head.result.clone(), rb.target.to_string()),
    )?;
    store
        .record_change(&change, &rb.rows, &[])
        .map_err(|e| e.to_string())?;
    let mut newest = vec![rb.target.clone()];
    newest.extend(newest_results(&rb.changes));
    let kept = cas
        .keep_snapshots(name, &newest)
        .map_err(|e| e.to_string())?;
    answer["recorded"] = json!(true);
    answer["kept"] = json!(
        kept.kept
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    );
    Ok((0, answer))
}

pub(crate) fn snapshot_rows(
    changes: &HashMap<i64, ProvChangeRecord>,
    order: &[(i64, i64, &'static str)],
) -> Vec<Value> {
    order
        .iter()
        .filter_map(|(id, depth, via)| {
            let c = changes.get(id)?;
            Some(json!({
                "ref": c.domain.strip_prefix(DOMAIN_PREFIX)?, "snapshot": c.result,
                "change_id": c.change_id, "rev": c.rev, "kind": c.kind.as_str(),
                "depth": depth, "via": via,
            }))
        })
        .collect()
}

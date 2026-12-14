//! Universal file provenance: Git & data-domain indexing, queries (`who`, `show`, `blast`),
//! planning (`revert`/`split`/`compose --plan`), landing hook, and durability reporting.

pub(crate) mod data;
pub(crate) mod durability;
pub(crate) mod index;
#[cfg(test)]
mod land_tests;
pub(crate) mod plan;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use spawn_postgres::provenance::{
    ProvChangeKind, ProvChangeRecord, ProvDirection, ProvEdgeKind, ProvEntryClass, ProvEntryRecord,
    ProvLink,
};

use crate::Flags;

pub(crate) const USAGE: &str = "usage: spawn prov index --source <source> [--repo <git dir>] \
     [--root <workspace root>]\n       \
     (records the Git history of the source's main and of its spawn/* branches; safe to run \
     again)\n       \
     spawn prov who <path>[:<line>] --source <source> [--repo <git dir>]\n       \
     spawn prov show <change id|task|commit> [--source <source>] [--repo <git dir>]\n       \
     spawn prov blast <change id|task|commit> [--source <source>] [--repo <git dir>]\n       \
     spawn prov revert --plan <change id|task|commit> --source <source> [--repo <git dir>] \
     [--onto <commit>]\n       \
     spawn prov split --plan <change id|task|commit> --paths <path>[,<path>...] --source \
     <source> [--repo <git dir>]\n       \
     spawn prov compose --plan <change id|task|commit>... --source <source> [--repo <git dir>] \
     [--onto <commit>]\n       \
     (a plan prints the result tree and the commands and writes nothing: it is carried out as \
     a task's candidate, through the gate)\n       \
     spawn prov snapshot <dir> --ref <name> [--cas <dir>] [--input <ref|sha256:<hex>>]... \
     [--code <commit>]... [--config <file>]... [--task N] [--digest-only]\n       \
     (a data directory outside every workspace: its manifest-v1 into spawn-cas, one revision \
     of data:<name>; the 3 newest snapshots keep their bytes, every manifest stays)\n       \
     spawn prov refs [--cas <dir>]\n       \
     spawn prov rollback [--plan] <ref> <snapshot> [--cas <dir>] [--task N]\n       \
     (moves the ref's head back to a snapshot it still keeps, as a revert revision; --plan \
     writes nothing)\n       \
     spawn prov durability [--source <source>] [--window-landings 50] [--window-days 14] \
     [--json]\n       \
     (shadow report: per preset, landed tasks and the confirmed defects charged to them; \
     never routes)";

const BLAST_DEPTH: u16 = 64;

fn print_pretty(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}

fn positional(rest: &[String]) -> Result<(String, Flags), String> {
    match rest.split_first() {
        Some((word, flags)) if !word.starts_with("--") => Ok((word.clone(), Flags::parse(flags)?)),
        _ => Err(USAGE.to_string()),
    }
}

fn resolve_target_with_repo(word: &str, repo: Option<&str>) -> Result<Target, String> {
    match target(word) {
        Ok(t) => Ok(t),
        Err(e) => {
            let repo = repo.ok_or_else(|| e.clone())?;
            index::Repo::open(repo)?
                .resolve(word)
                .map(Target::Commit)
                .ok_or(e)
        }
    }
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some(verb) = rest.first() else {
        return Err(USAGE.to_string());
    };
    let tail = &rest[1..];
    match verb.as_str() {
        "index" => {
            let flags = Flags::parse(tail)?;
            let source = flags.required("source")?;
            let repo = flags.get("repo").unwrap_or_else(|| source.clone());
            let root = crate::config::workspace_root(&flags).map(std::path::PathBuf::from);
            let mut git = index::Repo::open(&repo)?;
            let domain = index::domain_of(&source);
            let s = index::index_with(&crate::open_store()?, &mut git, &domain, root.as_deref())?;
            println!(
                "{}",
                json!({
                    "domain": domain, "recorded": s.recorded(), "edit": s.edits,
                    "land": s.lands, "import": s.imports, "main_commits_recorded_before": s.known,
                })
            );
            Ok(0)
        }
        "who" => {
            let (word, flags) = positional(tail)?;
            let source = flags.required("source")?;
            let repo = flags.get("repo").unwrap_or_else(|| source.clone());
            let git = index::Repo::open(&repo)?;
            print_pretty(&who(
                &crate::open_store()?,
                &git,
                &index::domain_of(&source),
                &word,
            )?);
            Ok(0)
        }
        "show" | "blast" => {
            let (word, flags) = positional(tail)?;
            let repo = flags.get("repo").or_else(|| flags.get("source"));
            let t = resolve_target_with_repo(&word, repo.as_deref())?;
            let store = crate::open_store()?;
            let ans = if verb == "show" {
                show(&store, &t)?
            } else {
                blast(&store, &t)?
            };
            print_pretty(&ans);
            Ok(0)
        }
        "revert" | "split" | "compose" => plan_command(verb, tail),
        "snapshot" | "refs" | "rollback" => data_command(verb, tail),
        "durability" => durability::command(tail),
        _ => Err(USAGE.to_string()),
    }
}

fn data_command(verb: &str, rest: &[String]) -> Result<i32, String> {
    match verb {
        "snapshot" => {
            let args = data::snapshot_args(rest)?;
            print_pretty(&data::snapshot(&crate::open_store()?, &args)?);
            Ok(0)
        }
        "refs" => {
            let flags = Flags::parse(rest)?;
            let cas = flags
                .get("cas")
                .map(|d| spawn_cas::Store::open(d).map_err(|e| e.to_string()))
                .transpose()?;
            print_pretty(&data::refs(&crate::open_store()?, cas.as_ref())?);
            Ok(0)
        }
        "rollback" => {
            let (words, planned, flags) = plan_arguments(rest)?;
            let [name, snapshot] = words.as_slice() else {
                return Err(USAGE.to_string());
            };
            let task = flags
                .get("task")
                .map(|t| t.parse::<i64>().map_err(|_| format!("bad task {t}")))
                .transpose()?;
            let cas = spawn_cas::Store::open(data::cas_dir(flags.get("cas").as_deref())?)
                .map_err(|e| e.to_string())?;
            let (code, answer) =
                data::rollback(&crate::open_store()?, &cas, name, snapshot, planned, task)?;
            print_pretty(&answer);
            Ok(code)
        }
        _ => Err(USAGE.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Change(String),
    Task(i64),
    Commit(String),
    Snapshot(String),
}

pub(crate) fn target(word: &str) -> Result<Target, String> {
    if let Some(name) = word.strip_prefix(data::DOMAIN_PREFIX) {
        data::check_ref(name)?;
        return Ok(Target::Change(data::change_id_of(name)));
    }
    if word.contains(':') {
        return data::parse_digest(word).map(|d| Target::Snapshot(d.to_string()));
    }
    if spawn_cas::is_hex64(&word.to_ascii_lowercase()) {
        return Err(data::parse_digest(word)
            .err()
            .unwrap_or_else(|| format!("{word}: an unprefixed digest")));
    }
    if word.len() == 27
        && word.starts_with('c')
        && word[1..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    {
        return Ok(Target::Change(word.to_string()));
    }
    if !word.is_empty() && word.len() <= 18 && word.bytes().all(|b| b.is_ascii_digit()) {
        return word
            .parse()
            .map(Target::Task)
            .map_err(|_| format!("bad task {word}"));
    }
    if word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(Target::Commit(word.to_ascii_lowercase()));
    }
    Err(format!(
        "{word:?} is no change id (c and 26 base32 characters), task number, full commit id, \
         data:<ref> or sha256:<hex> snapshot"
    ))
}

pub(crate) fn change_json(c: &ProvChangeRecord) -> Value {
    json!({
        "id": c.id, "change_id": c.change_id, "rev": c.rev, "kind": c.kind.as_str(),
        "domain": c.domain, "agent_id": c.agent_id, "execution_id": c.execution_id,
        "task_id": c.task_id, "preset_id": c.preset_id, "model_label": c.model_label,
        "transcript_ref": c.transcript_ref, "attributed": c.attributed.as_str(),
        "base": c.base, "result": c.result, "boundary": c.boundary.as_str(), "at_ms": c.at_ms,
    })
}

fn entry_json(e: &ProvEntryRecord, origins: &HashMap<i64, ProvChangeRecord>) -> Value {
    let origin = e.origin.and_then(|id| origins.get(&id));
    json!({
        "path": e.path, "before": e.before, "after": e.after, "size": e.size,
        "class": e.class.as_str(), "origin": e.origin,
        "origin_change_id": origin.map(|c| c.change_id.clone()),
        "origin_rev": origin.map(|c| c.rev),
    })
}

fn changes_by_id(
    store: &PostgresStore,
    ids: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, ProvChangeRecord>, String> {
    let mut found = HashMap::new();
    for id in ids {
        if !found.contains_key(&id)
            && let Some(c) = store.prov_change_by_id(id).map_err(|e| e.to_string())?
        {
            found.insert(id, c);
        }
    }
    Ok(found)
}

pub(crate) fn changes_of(
    store: &PostgresStore,
    target: &Target,
) -> Result<Vec<ProvChangeRecord>, String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    Ok(match target {
        Target::Change(cid) => {
            let (mut out, mut rev) = (Vec::new(), 1);
            while let Some(c) = store.prov_change(cid, rev).map_err(err)? {
                out.push(c);
                rev += 1;
            }
            out
        }
        Target::Task(task) => store.prov_changes_for_task(*task).map_err(err)?,
        Target::Commit(commit) => store
            .prov_changes_for_result(&index::git1(commit))
            .map_err(err)?,
        Target::Snapshot(snapshot) => store.prov_changes_for_result(snapshot).map_err(err)?,
    })
}

pub(crate) fn show(store: &PostgresStore, target: &Target) -> Result<Value, String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let mut shown = Vec::new();
    for change in changes_of(store, target)? {
        let entries = store.prov_entries(change.id).map_err(err)?;
        let origins = changes_by_id(store, entries.iter().filter_map(|e| e.origin))?;
        let edges: Vec<Value> = store
            .prov_edges(change.id)
            .map_err(err)?
            .iter()
            .map(|e| json!({"kind": e.kind.as_str(), "dst": e.dst, "detail": e.detail, "at_ms": e.at_ms}))
            .collect();
        shown.push(json!({
            "change": change_json(&change),
            "entries": entries.iter().map(|e| entry_json(e, &origins)).collect::<Vec<_>>(),
            "edges": edges,
        }));
    }
    Ok(json!({ "changes": shown }))
}

pub(crate) fn path_and_line(word: &str) -> Result<(String, Option<u32>), String> {
    if let Some((path, line)) = word.rsplit_once(':')
        && !line.is_empty()
        && line.bytes().all(|b| b.is_ascii_digit())
    {
        let n: u32 = line.parse().map_err(|_| format!("bad line {line}"))?;
        if n == 0 {
            return Err("lines count from 1".to_string());
        }
        return Ok((path.to_string(), Some(n)));
    }
    Ok((word.to_string(), None))
}

fn folded(path: &str) -> Option<&str> {
    path.split_once('/').map(|(top, _)| top)
}

fn change_for_commit(
    store: &PostgresStore,
    domain: &str,
    commit: &str,
) -> Result<Option<ProvChangeRecord>, String> {
    Ok(store
        .prov_changes_for_result(&index::git1(commit))
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|c| c.domain == domain))
}

fn origin_of(
    store: &PostgresStore,
    change: &ProvChangeRecord,
    path: &str,
) -> Result<(Option<ProvEntryRecord>, Option<ProvChangeRecord>), String> {
    let history = store
        .prov_path_history(&change.domain, path, folded(path))
        .map_err(|e| e.to_string())?;
    let Some((_, entry)) = history.into_iter().find(|(found, _)| found.id == change.id) else {
        return Ok((None, None));
    };
    let origin = entry
        .origin
        .map(|id| store.prov_change_by_id(id).map_err(|e| e.to_string()))
        .transpose()?
        .flatten();
    Ok((Some(entry), origin))
}

pub(crate) fn who(
    store: &PostgresStore,
    repo: &index::Repo,
    domain: &str,
    word: &str,
) -> Result<Value, String> {
    let (path, line) = path_and_line(word)?;
    let main = repo
        .resolve(index::MAIN)
        .ok_or_else(|| format!("the repository has no {}", index::MAIN))?;
    let commit = match line {
        Some(line) => {
            let range = format!("{line},{line}");
            let blame = repo.git(&["blame", "--porcelain", "-L", &range, &main, "--", &path])?;
            String::from_utf8_lossy(&blame)
                .split_whitespace()
                .next()
                .map(str::to_string)
                .ok_or_else(|| format!("git blame names no commit for {path}:{line}"))?
        }
        None => String::from_utf8_lossy(&repo.git(&[
            "log",
            "--first-parent",
            "-1",
            "--format=%H",
            &main,
            "--",
            &path,
        ])?)
        .trim()
        .to_string(),
    };
    if commit.is_empty() {
        return Err(format!("main never held {path}"));
    }
    let mut change = change_for_commit(store, domain, &commit)?;
    let mut via = change.as_ref().map(|_| "commit");
    let message =
        String::from_utf8_lossy(&repo.git(&["log", "-1", "--format=%B", &commit, "--"])?)
            .into_owned();
    if change.is_none() {
        let tr = index::trailers(&message);
        if let (Some(task), Some(head)) = (tr.task, tr.head) {
            let cid = index::change_id(domain, &index::land_key(task, &head));
            change = changes_of(store, &Target::Change(cid))?.pop();
            if change.is_some() {
                via = Some("trailers");
            }
        }
    }
    let (entry, origin) = match (&change, line) {
        (Some(c), None) => origin_of(store, c, &path)?,
        _ => (None, None),
    };
    let author = origin.as_ref().or(change.as_ref());
    Ok(json!({
        "path": path, "line": line, "granularity": if line.is_some() { "line" } else { "file" },
        "commit": commit, "indexed": change.is_some(), "via": via,
        "change": change.as_ref().map(change_json), "spawn_change": spawn_changes(&message),
        "entry": entry.as_ref().map(|e| entry_json(e, &HashMap::new())),
        "origin": origin.as_ref().map(change_json),
        "agent_id": author.map(|c| c.agent_id.clone()),
        "execution_id": author.and_then(|c| c.execution_id.clone()),
        "task_id": author.and_then(|c| c.task_id),
        "attributed": author.map(|c| c.attributed.as_str()),
    }))
}

pub(crate) fn who_recorded(
    store: &PostgresStore,
    domain: Option<&str>,
    path: &str,
) -> Result<Value, String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let history = if let Some(d) = domain {
        store
            .prov_path_history(d, path, folded(path))
            .map_err(err)?
    } else {
        let mut domains: Vec<String> = store
            .prov_changes_for_path(path)
            .map_err(err)?
            .into_iter()
            .map(|c| c.domain)
            .collect();
        domains.sort();
        domains.dedup();
        let mut all = Vec::new();
        for d in domains {
            all.extend(
                store
                    .prov_path_history(&d, path, folded(path))
                    .map_err(err)?,
            );
        }
        all.sort_by_key(|(c, _)| (c.at_ms, c.id));
        all
    };
    let last = history
        .iter()
        .rev()
        .find(|(c, _)| matches!(c.kind, ProvChangeKind::Land | ProvChangeKind::Import));
    let origins = changes_by_id(store, history.iter().filter_map(|(_, e)| e.origin))?;
    let origin = last.and_then(|(_, e)| e.origin.and_then(|id| origins.get(&id)));
    let author = origin.or(last.map(|(c, _)| c));
    Ok(json!({
        "path": path, "granularity": "file", "indexed": last.is_some(),
        "change": last.map(|(c, _)| change_json(c)),
        "entry": last.map(|(_, e)| entry_json(e, &origins)),
        "origin": origin.map(change_json),
        "agent_id": author.map(|c| c.agent_id.clone()),
        "execution_id": author.and_then(|c| c.execution_id.clone()),
        "task_id": author.and_then(|c| c.task_id),
        "attributed": author.map(|c| c.attributed.as_str()),
        "history": history.iter().map(|(c, e)| json!({
            "change": change_json(c), "entry": entry_json(e, &origins),
        })).collect::<Vec<_>>(),
    }))
}

pub(crate) fn source_change(source: &str, task: i64) -> String {
    index::change_id(&index::domain_of(source), &index::edit_task_key(task))
}

pub(crate) fn spawn_changes(message: &str) -> Vec<String> {
    let text = message.trim_end();
    let last = text.rsplit("\n\n").next().unwrap_or_default();
    if last.len() == text.len() {
        return Vec::new();
    }
    last.lines()
        .filter_map(|l| l.strip_prefix("Spawn-Change: "))
        .map(|id| id.trim().to_string())
        .filter(|id| matches!(target(id), Ok(Target::Change(_))))
        .collect()
}

#[cfg(test)]
thread_local! {
    pub(crate) static HOOK_UNREACHABLE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Landed {
    Recorded(index::Summary),
    Already,
    NotIndexed,
}

pub(crate) fn record_land(
    store: &PostgresStore,
    mirror: &Path,
    source: &str,
    candidate: &str,
) -> Result<Landed, String> {
    #[cfg(test)]
    if HOOK_UNREACHABLE.with(std::cell::Cell::get) {
        return Err("the database is unreachable (a test made it so)".to_string());
    }
    let domain = index::domain_of(source);
    let mirror_path = mirror.to_string_lossy().to_string();
    if change_for_commit(store, &domain, candidate)?.is_some() {
        return Ok(Landed::Already);
    }
    let mut repo = index::Repo::open(&mirror_path)?;
    let commit = repo.commit(candidate)?;
    let is_fresh = || store.prov_head(&domain).map(|h| h.is_none());
    match commit.parents.first() {
        Some(first) if change_for_commit(store, &domain, first)?.is_some() => {}
        _ if is_fresh().map_err(|e| e.to_string())? => {}
        _ => return Ok(Landed::NotIndexed),
    }
    drop(repo);
    let view = plan::View::of(&mirror_path)?;
    view.git(&["update-ref", index::MAIN, candidate])?;
    let mut repo = index::Repo::open(&view.path())?;
    Ok(Landed::Recorded(index::index_with(
        store,
        &mut repo,
        &domain,
        mirror_root(mirror),
    )?))
}

pub(crate) fn mirror_root(mirror: &Path) -> Option<&Path> {
    let sources = mirror.parent()?;
    (sources.file_name()? == ".sources").then(|| sources.parent())?
}

pub(crate) fn record_land_logged(
    store: &PostgresStore,
    mirror: &Path,
    source: &str,
    task: i64,
    candidate: &str,
) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        record_land(store, mirror, source, candidate)
    })) {
        Ok(Ok(Landed::Recorded(s))) => println!(
            "integrate: task {task}: provenance recorded {} change(s) for {candidate}",
            s.recorded()
        ),
        Ok(Ok(Landed::Already)) => {}
        Ok(Ok(Landed::NotIndexed)) => println!(
            "integrate: task {task}: provenance not recorded: main's history is not indexed in {} yet (spawn prov index records it)",
            index::domain_of(source)
        ),
        Ok(Err(e)) => eprintln!(
            "integrate: task {task}: provenance not recorded (spawn prov index records it later): {e}"
        ),
        Err(_) => eprintln!(
            "integrate: task {task}: provenance not recorded (the hook panicked; spawn prov index records it later)"
        ),
    }
}

fn link_name(link: ProvLink) -> &'static str {
    match link {
        ProvLink::Edge(kind) => kind.as_str(),
        ProvLink::Origin => "origin",
    }
}

pub(crate) fn blast(store: &PostgresStore, target: &Target) -> Result<Value, String> {
    let start = changes_of(store, target)?;
    let (after, landed_by) = later_on_paths(store, &start)?;
    let named = match target {
        Target::Commit(c) => Some(index::git1(c)),
        Target::Snapshot(s) => Some(s.clone()),
        Target::Change(_) | Target::Task(_) => None,
    };
    let users = match &named {
        Some(d) if start.is_empty() => store.prov_changes_using(d).map_err(|e| e.to_string())?,
        _ => Vec::new(),
    };
    let (radius, used) = dependents(store, &start, &users, named.as_deref().unwrap_or_default())?;
    let mut order: Vec<(i64, i64, &'static str)> =
        start.iter().map(|c| (c.id, 0, "target")).collect();
    let mut reached: Vec<(i64, i64, &'static str)> = radius
        .iter()
        .map(|(id, v)| {
            let via = match v["via"].as_str() {
                Some("used") => "used",
                Some("includes") => "includes",
                Some("supersedes") => "supersedes",
                Some("redacts") => "redacts",
                _ => "origin",
            };
            (*id, v["depth"].as_i64().unwrap_or_default(), via)
        })
        .collect();
    reached.sort_by_key(|(id, d, _)| (*d, *id));
    order.extend(reached);
    let snapshots = data::snapshot_rows(
        &changes_by_id(store, order.iter().map(|(id, ..)| *id))?,
        &order,
    );
    let by_depth = |map: BTreeMap<i64, Value>| {
        let mut vals: Vec<(i64, i64, Value)> = map
            .into_iter()
            .map(|(id, v)| (v["depth"].as_i64().unwrap_or_default(), id, v))
            .collect();
        vals.sort_by_key(|(d, id, _)| (*d, *id));
        vals.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>()
    };
    Ok(json!({
        "indexed": !start.is_empty(),
        "changes": start.iter().map(change_json).collect::<Vec<_>>(),
        "later": after, "landed_by": landed_by,
        "radius": by_depth(radius), "used": by_depth(used), "snapshots": snapshots,
    }))
}

fn later_on_paths(
    store: &PostgresStore,
    start: &[ProvChangeRecord],
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let ids: HashSet<i64> = start.iter().map(|c| c.id).collect();
    let cids: HashSet<&str> = start.iter().map(|c| c.change_id.as_str()).collect();
    let mut paths: BTreeMap<(String, String), (i64, i64, bool)> = BTreeMap::new();
    for c in start {
        for e in store.prov_entries(c.id).map_err(err)? {
            let at = (c.at_ms, c.id, e.class == ProvEntryClass::Tree);
            paths
                .entry((c.domain.clone(), e.path))
                .and_modify(|s| {
                    if (at.0, at.1) < (s.0, s.1) {
                        *s = at;
                    }
                })
                .or_insert(at);
        }
    }
    let mut later: BTreeMap<(i64, i64), (ProvChangeRecord, Vec<String>)> = BTreeMap::new();
    for ((domain, path), (at_ms, id, tree)) in &paths {
        let fold = if *tree { None } else { folded(path) };
        for (other, _) in store.prov_path_history(domain, path, fold).map_err(err)? {
            if ids.contains(&other.id) || (other.at_ms, other.id) <= (*at_ms, *id) {
                continue;
            }
            let row = later
                .entry((other.at_ms, other.id))
                .or_insert_with(|| (other.clone(), Vec::new()));
            if !row.1.contains(path) {
                row.1.push(path.clone());
            }
        }
    }
    let (mut landed_by, mut after) = (Vec::new(), Vec::new());
    for (c, touched) in later.into_values() {
        let shown = json!({"change": change_json(&c), "paths": touched});
        let lands_it = c.kind == ProvChangeKind::Land
            && store
                .prov_edges(c.id)
                .map_err(err)?
                .iter()
                .any(|e| e.kind == ProvEdgeKind::Includes && cids.contains(e.dst.as_str()));
        if lands_it {
            landed_by.push(shown);
        } else {
            after.push(shown);
        }
    }
    Ok((after, landed_by))
}

#[derive(Default)]
struct Radius {
    start: HashSet<i64>,
    nodes: BTreeMap<i64, Value>,
    depths: HashMap<i64, i64>,
    used: BTreeMap<i64, Value>,
}

impl Radius {
    fn add(&mut self, id: i64, depth: i64, shown: Value, by_used: bool) {
        if self.start.contains(&id) || self.depths.get(&id).is_some_and(|d| *d <= depth) {
            return;
        }
        self.depths.insert(id, depth);
        if by_used {
            self.used.insert(id, shown.clone());
        } else {
            self.used.remove(&id);
        }
        self.nodes.insert(id, shown);
    }
}

#[allow(clippy::type_complexity)]
fn dependents(
    store: &PostgresStore,
    start: &[ProvChangeRecord],
    users: &[(ProvChangeRecord, ProvEdgeKind)],
    label: &str,
) -> Result<(BTreeMap<i64, Value>, BTreeMap<i64, Value>), String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let mut names: HashMap<i64, String> = start
        .iter()
        .map(|c| (c.id, format!("{}#{}", c.change_id, c.rev)))
        .collect();
    let mut found = Radius {
        start: start.iter().map(|c| c.id).collect(),
        ..Radius::default()
    };
    let mut walks: Vec<(&ProvChangeRecord, i64, Vec<String>, bool)> =
        start.iter().map(|c| (c, 0, Vec::new(), true)).collect();
    for (u, kind) in users {
        let name = format!("{}#{}", u.change_id, u.rev);
        names.insert(u.id, name.clone());
        let is_used = *kind == ProvEdgeKind::Used;
        found.add(
            u.id,
            1,
            json!({
                "change_id": u.change_id, "rev": u.rev, "agent_id": u.agent_id,
                "depth": 1, "via": kind.as_str(), "path": [label, name],
            }),
            is_used,
        );
        walks.push((u, 1, vec![label.to_string()], is_used));
    }
    for (change, offset, prefix, prefix_used) in walks {
        let nodes = store
            .prov_blast_radius(change.id, ProvDirection::Forward, BLAST_DEPTH)
            .map_err(err)?;
        let links: HashMap<i64, ProvLink> = nodes.iter().map(|n| (n.id, n.via)).collect();
        for n in &nodes {
            names.insert(n.id, format!("{}#{}", n.change_id, n.rev));
        }
        for n in nodes {
            let depth = i64::from(n.depth) + offset;
            let mut path = prefix.clone();
            path.extend(
                n.path
                    .iter()
                    .map(|id| names.get(id).cloned().unwrap_or_else(|| id.to_string())),
            );
            let by_used = prefix_used
                && n.path
                    .iter()
                    .skip(1)
                    .all(|id| links.get(id) == Some(&ProvLink::Edge(ProvEdgeKind::Used)));
            found.add(
                n.id,
                depth,
                json!({
                    "change_id": n.change_id, "rev": n.rev, "agent_id": n.agent_id,
                    "depth": depth, "via": link_name(n.via), "path": path,
                }),
                by_used,
            );
        }
    }
    Ok((found.nodes, found.used))
}

fn plan_arguments(rest: &[String]) -> Result<(Vec<String>, bool, Flags), String> {
    let (mut words, mut planned, mut pairs, mut it) = (Vec::new(), false, Vec::new(), rest.iter());
    while let Some(word) = it.next() {
        if word == "--plan" {
            planned = true;
        } else if word.starts_with("--") {
            pairs.push(word.clone());
            pairs.push(
                it.next()
                    .ok_or_else(|| format!("{word} needs a value"))?
                    .clone(),
            );
        } else {
            words.push(word.clone());
        }
    }
    Ok((words, planned, Flags::parse(&pairs)?))
}

fn planned_change(
    store: &PostgresStore,
    domain: &str,
    target: &Target,
) -> Result<ProvChangeRecord, String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let in_domain = |c: &ProvChangeRecord| c.domain == domain;
    match target {
        Target::Snapshot(s) => Err(format!(
            "{s} is a data snapshot: a Git plan applies commits (spawn prov rollback --plan <ref> <snapshot> plans a data ref's)"
        )),
        Target::Commit(c) => change_for_commit(store, domain, c)?
            .ok_or_else(|| format!("{c} has no Change in {domain} (spawn prov index records it)")),
        Target::Task(t) => changes_of(store, target)?
            .into_iter()
            .rfind(|c| in_domain(c) && c.kind == ProvChangeKind::Land)
            .ok_or_else(|| format!("task {t} has no landing in {domain}")),
        Target::Change(cid) => {
            let last = changes_of(store, target)?
                .into_iter()
                .rfind(in_domain)
                .ok_or_else(|| format!("{cid} is no Change of {domain}"))?;
            if last.kind != ProvChangeKind::Edit {
                return Ok(last);
            }
            let mut landings = Vec::new();
            for node in store
                .prov_blast_radius(last.id, ProvDirection::Forward, 1)
                .map_err(err)?
            {
                if node.via == ProvLink::Edge(ProvEdgeKind::Includes)
                    && let Some(c) = store.prov_change_by_id(node.id).map_err(err)?
                    && c.kind == ProvChangeKind::Land
                    && in_domain(&c)
                {
                    landings.push(c);
                }
            }
            landings.sort_by_key(|c| (c.at_ms, c.id));
            landings.pop().ok_or_else(|| {
                format!("{cid} has not landed: name one of its commits to plan on a checkpoint")
            })
        }
    }
}

fn pick_of(repo: &mut index::Repo, change: &ProvChangeRecord) -> Result<plan::Pick, String> {
    let recorded = change
        .result
        .strip_prefix("git1:")
        .ok_or_else(|| format!("{} is no git commit", change.result))?;
    let result = repo
        .resolve(recorded)
        .ok_or_else(|| format!("the repository does not hold {recorded}"))?;
    let commit = repo.commit(&result)?;
    let base = commit
        .parents
        .first()
        .cloned()
        .ok_or_else(|| format!("{result} is a root commit: there is no plan for it"))?;
    Ok(plan::Pick {
        label: format!("{}#{}", change.change_id, change.rev),
        base,
        result,
        merge: commit.parents.len() > 1,
    })
}

fn plan_command(verb: &str, rest: &[String]) -> Result<i32, String> {
    let (words, planned, flags) = plan_arguments(rest)?;
    if !planned {
        return Err(format!(
            "only `spawn prov {verb} --plan` is built: a {verb} is carried out as an ordinary candidate branch, through the gate (decisions B4)\n{USAGE}"
        ));
    }
    if matches!((verb, words.len()), ("compose", 0)) || (verb != "compose" && words.len() != 1) {
        return Err(USAGE.to_string());
    }
    let source = flags.required("source")?;
    let repo_path = flags.get("repo").unwrap_or_else(|| source.clone());
    let domain = index::domain_of(&source);
    let mut repo = index::Repo::open(&repo_path)?;
    let store = crate::open_store()?;
    let mut picks = Vec::new();
    for word in &words {
        let t = match target(word) {
            Ok(t) => t,
            Err(e) => Target::Commit(repo.resolve(word).ok_or(e)?),
        };
        picks.push(pick_of(&mut repo, &planned_change(&store, &domain, &t)?)?);
    }
    let onto = match flags.get("onto") {
        Some(o) => repo
            .resolve(&o)
            .ok_or_else(|| format!("{o} names no commit"))?,
        None => repo
            .resolve(index::MAIN)
            .ok_or_else(|| format!("the repository has no {}", index::MAIN))?,
    };
    let view = plan::View::of(&repo_path)?;
    let wanted = flags
        .get("paths")
        .map(|p| plan::wanted_paths(&p))
        .unwrap_or_default();
    for w in &wanted {
        if let plan::Wanted::Part { path, lines } = w {
            print_pretty(&plan::refusal(&view, verb, &picks[0], path, lines));
            return Ok(1);
        }
    }
    let answer = match verb {
        "revert" => {
            if !wanted.is_empty() {
                return Err("revert takes no --paths: split the Change first".to_string());
            }
            plan::revert(&view, &onto, &picks[0])?
        }
        "split" => {
            let paths: Vec<String> = wanted
                .into_iter()
                .filter_map(|w| match w {
                    plan::Wanted::Whole(p) => Some(p),
                    plan::Wanted::Part { .. } => None,
                })
                .collect();
            if paths.is_empty() {
                return Err("split needs --paths <path>[,<path>...]".to_string());
            }
            plan::split(&view, &picks[0], &paths)?
        }
        _ => {
            if !wanted.is_empty() {
                return Err(
                    "compose takes whole Changes: split one first (spawn prov split --plan --paths)"
                        .to_string(),
                );
            }
            plan::compose(&view, &onto, &picks)?
        }
    };
    print_pretty(&answer);
    Ok(0)
}

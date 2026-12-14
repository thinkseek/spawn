//! The feature map's live snapshot (`mission_feature_maps`): each open Git
//! mission's registry, coverage and relative backlog at its local main, and a
//! sync task when main has none or one leaving files wild or stale. Run under
//! `spawn integrate`'s lock (I7). Missions sharing a source share one sync
//! owner, a gated one when any of them is gated (I8). A head syncs once (I1),
//! never beside a task in flight on its source (I2); clean resets the attempts
//! (I3), [`MAX_ATTEMPTS`] alert and stop (I4); nothing in scope (I5) or a
//! halted, paused mission (I6) waits.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::feature_coverage::{
    BoundaryPolicy, FeatureRegistry, InventoryEntry, SCHEMA_VERSION, ScanCounts, scan_coverage,
};
use spawn_postgres::PostgresStore;

use crate::dispatch::digest::{read_local_main, watched_local_sources};
use crate::feature_inventory::DEFAULT_REGISTRY_REL as REGISTRY;

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

/// Unclean syncs in a row after which no sync task is dispatched (I4).
const MAX_ATTEMPTS: i32 = 3;

/// Sync each watched source's missions: land, snapshot and dispatch.
pub(crate) fn sync(store: &PostgresStore) {
    if let Err(error) = sync_all(store) {
        eprintln!("integrate: feature sync: {error}");
    }
}

fn sync_all(store: &PostgresStore) -> Fallible<()> {
    let watched = watched_local_sources(store)?;
    if watched.is_empty() {
        return Ok(());
    }
    let rows = store.feature_sync_rows()?;
    let (missions, blockers) = (store.feature_missions()?, store.mission_blockers()?);
    let mut by_source: BTreeMap<&str, Vec<(Value, Value, bool)>> = BTreeMap::new();
    for mission in missions.as_array().into_iter().flatten() {
        let Some(source) = mission["sources"][0]
            .as_str()
            .filter(|s| watched.contains_key(*s))
        else {
            continue;
        };
        let id = &mission["id"];
        let blocked = blockers
            .as_array()
            .into_iter()
            .flatten()
            .find(|b| b["id"] == *id)
            .is_some_and(|b| b["halt"].is_object() || b["paused"].is_object());
        let row = rows[id.to_string()].clone();
        by_source
            .entry(source)
            .or_default()
            .push((mission.clone(), row, blocked));
    }
    for (source, members) in by_source {
        if let Err(error) = sync_source(store, source, &members) {
            eprintln!("integrate: feature sync: {source}: {error}");
        }
    }
    Ok(())
}

/// State of a member mission's pending feature-map sync task.
enum PendingSync<'a> {
    None,
    /// Task exists and is no longer in flight (`landed`, `cancelled`, or
    /// `accepted` on an ungated mission).
    Settled(&'a Value),
    /// Task is still running (or `accepted` awaiting a gate).
    InFlight(&'a Value),
}

impl<'a> PendingSync<'a> {
    const fn task(&self) -> Option<&'a Value> {
        match *self {
            Self::None => None,
            Self::Settled(task) | Self::InFlight(task) => Some(task),
        }
    }

    const fn is_in_flight(&self) -> bool {
        matches!(self, Self::InFlight(_))
    }
}

/// One mission on a source: its row, snapshot row, and pending sync task state.
struct Member<'a> {
    id: i64,
    mission: &'a Value,
    row: &'a Value,
    blocked: bool,
    gated: bool,
    pending: PendingSync<'a>,
}

/// Sync the `members` (mission, snapshot row, blocked) whose source is
/// `source`: settle each one's pending task (landing an accepted one only
/// when no mission on the source is gated: a gated one lands through its
/// gate), snapshot a new main, and dispatch for the one sync owner when due.
fn sync_source(
    store: &PostgresStore,
    source: &str,
    members: &[(Value, Value, bool)],
) -> Fallible<()> {
    let members: Vec<Member> = members
        .iter()
        .map(|(mission, row, blocked)| member(mission, row, *blocked))
        .collect();
    let source_has_gated = members.iter().any(|m| m.gated);
    for m in members.iter().filter(|m| !m.blocked) {
        let Some(task) = m.pending.task() else {
            continue;
        };
        let synced = m.row["sync_commit"].as_str();
        if !m.gated && task["state"] == "accepted" {
            let said = if source_has_gated {
                "not landed: a gated mission shares the source".to_string()
            } else {
                land(store, source, task, synced).unwrap_or_else(|why| format!("not landed: {why}"))
            };
            println!("integrate: feature sync: task {}: {said}", task["id"]);
        }
        if !m.pending.is_in_flight() {
            store.feature_map_sync_mark(m.id, synced, None, attempts(m.row)?)?;
        }
    }
    let Some(head) = read_local_main(source)? else {
        return Ok(());
    };
    let due: Vec<(&Member, Option<String>)> = members
        .iter()
        .map(|m| (m, relative_backlog(m.mission)))
        .filter(|(m, dir)| {
            m.row["head_commit"].as_str() != Some(&head)
                || dir.is_some() && m.row["has_backlog"] != true
        })
        .collect();
    if due.is_empty() {
        return Ok(());
    }
    let found = crate::sources::main_blob(Path::new(source), REGISTRY)?;
    let parsed = found.as_deref().and_then(|t| serde_json::from_str(t).ok());
    let counts = coverage(source, &head, parsed.as_ref())?;
    let clean = parsed.is_some() && counts.unassociated_wild == 0 && counts.stale_references == 0;
    for (m, dir) in due {
        let backlog = dir
            .as_deref()
            .map(|dir| backlog_snapshot(source, dir))
            .transpose()?;
        store.feature_map_upsert(
            m.id,
            &head,
            REGISTRY,
            found.as_deref(),
            &json!(counts),
            clean,
            backlog.as_ref(),
        )?;
    }
    let source_in_flight = members.iter().any(|m| m.pending.is_in_flight());
    let source_synced_head = members
        .iter()
        .any(|m| m.row["sync_commit"].as_str() == Some(&head));
    // One owner per source, gated whenever any mission on it is (I8).
    let owner = members.iter().find(|m| {
        !m.blocked
            && owns_source_map(m.mission)
            && !own_map(m.mission)
            && (m.gated || !source_has_gated)
    });
    let Some(owner) = owner else {
        return Ok(());
    };
    if clean || counts.in_scope == 0 || source_in_flight || source_synced_head {
        return Ok(());
    }
    dispatch(store, owner, &head, &counts)
}

fn member<'a>(mission: &'a Value, row: &'a Value, blocked: bool) -> Member<'a> {
    let gated = !mission["gate"].is_null();
    let tasks = mission["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let pending = match tasks.iter().find(|t| t["id"] == row["sync_task"]) {
        None => PendingSync::None,
        Some(task) => {
            // In flight until landed or cancelled; accepted work waits only for a gate.
            let status = task["state"].as_str().unwrap_or("cancelled");
            let in_flight = !matches!(status, "landed" | "cancelled" | "accepted")
                || (gated && status == "accepted");
            if in_flight {
                PendingSync::InFlight(task)
            } else {
                PendingSync::Settled(task)
            }
        }
    };
    let id = mission["id"].as_i64().unwrap_or_default();
    Member {
        id,
        mission,
        row,
        blocked,
        gated,
        pending,
    }
}

fn attempts(row: &Value) -> Fallible<i32> {
    Ok(i32::try_from(row["sync_attempts"].as_i64().unwrap_or(0))?)
}

/// Whether `mission` names a registry of its own, which no sync writes.
fn own_map(mission: &Value) -> bool {
    let feats = mission["objectives"]["features"].as_str();
    feats.is_some_and(|f| !Path::new(f).ends_with(REGISTRY))
}

/// Whether the source's [`REGISTRY`] at its main is `mission`'s feature map
/// at all (docs/feature-map.md): always, without objectives; of an objectives
/// mission, only when its backlog is a directory of the source (as
/// `spawn project up` provisions) or it names `REGISTRY` itself. A mission
/// pursuing an absolute backlog elsewhere reads that controller's objectives,
/// and a sync task beside them would take its one objective slot (e2e: the
/// mission got its objective's task and a sync task beside it, no objective
/// assigned again).
fn owns_source_map(mission: &Value) -> bool {
    let Some(backlog) = mission["objectives"]["backlog"].as_str() else {
        return true;
    };
    !Path::new(backlog).is_absolute()
        || mission["objectives"]["features"]
            .as_str()
            .is_some_and(|features| Path::new(features).ends_with(REGISTRY))
}

/// `mission`'s backlog when it is a directory of its source's main.
fn relative_backlog(mission: &Value) -> Option<String> {
    let backlog = mission["objectives"]["backlog"].as_str()?;
    if Path::new(backlog).is_absolute() {
        return None;
    }
    crate::objectives::mirror_directory(backlog).ok()
}

/// The backlog directory `dir` as main holds it: `{path, files: [{path, text}]}`.
fn backlog_snapshot(source: &str, dir: &str) -> Fallible<Value> {
    let blobs = crate::sources::main_blobs(Path::new(source), dir, ".json")?;
    let files: Vec<Value> = blobs
        .into_iter()
        .map(|(path, text)| json!({"path": path, "text": text}))
        .collect();
    Ok(json!({"path": dir, "files": files}))
}

/// Dispatch a sync task for `owner` at `head`, or alert past the cap (I4).
fn dispatch(
    store: &PostgresStore,
    owner: &Member,
    head: &str,
    counts: &ScanCounts,
) -> Fallible<()> {
    let id = owner.id;
    let attempts = attempts(owner.row)?;
    let synced = owner.row["sync_commit"].as_str();
    if attempts >= MAX_ATTEMPTS {
        let alert = json!({"type": "alert.fired", "kind": "feature_map_sync_stuck",
            "key": format!("feature_map_sync:{id}:{}", synced.unwrap_or(head)),
            "subject": format!("mission #{id}"), "text": format!("mission {id}: {REGISTRY} is \
                still not clean at {head} after {attempts} sync tasks; none is dispatched")});
        return match store.alert_record(&alert) {
            Err(error) if !error.to_string().contains("was already fired") => Err(error.into()),
            _ => Ok(()),
        };
    }
    let (wild, stale) = (counts.unassociated_wild, counts.stale_references);
    let brief = format!(
        "Generate or update {REGISTRY} so that every in-scope file belongs to a feature (now \
         {wild} wild) and no feature names a missing file (now {stale} stale): `spawn features \
         check --purity enforce --deps enforce` must pass. Change {REGISTRY} and nothing else."
    );
    let spec = format!("--mission {id} --kind ephemeral --worker feature-map-sync --brief");
    let args = [spec.split(' ').map(str::to_string).collect(), vec![brief]].concat();
    let flags = crate::Flags::parse(&args)?;
    let answer = crate::missions::assign_with_reader(store, &flags, &mut std::io::empty())?;
    let task = answer["task"].as_i64().ok_or("task assign named no task")?;
    println!("integrate: feature sync: mission {id}: task {task} syncs {REGISTRY} at {head}");
    store.feature_map_sync_mark(id, Some(head), Some(task), attempts + 1)?;
    Ok(())
}

/// Coverage at `head`; no registry is the generic boundary, every file wild.
fn coverage(source: &str, head: &str, registry: Option<&FeatureRegistry>) -> Fallible<ScanCounts> {
    let listed = crate::sources::git(&["--git-dir", source, "ls-tree", "-r", "-l", "-z", head])?;
    let inventory: Vec<InventoryEntry> = listed
        .split('\0')
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let fields: Vec<&str> = meta.split_whitespace().collect();
            (fields.get(1) == Some(&"blob")).then(|| InventoryEntry {
                path: path.to_string(),
                tracked: true,
                size_bytes: fields.get(3).map_or(0, |size| size.parse().unwrap_or(0)),
                sha256: None,
            })
        })
        .collect();
    let generic = FeatureRegistry {
        schema_version: SCHEMA_VERSION,
        initiative_id: "project".to_string(),
        boundary: BoundaryPolicy::default_generic_boundary("project"),
        features: Vec::new(),
        intent: Vec::new(),
    };
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    Ok(scan_coverage(registry.unwrap_or(&generic), &inventory, now).counts)
}

/// Land an ungated mission's accepted sync `task`, fail-closed: only a branch
/// changing the registry alone to one clean at it, merged by CAS onto the
/// main it was dispatched at (`expected_base`) and recorded as the source's
/// move, so no mission's baseline is left behind. A main already clean is
/// left as it is.
fn land(
    store: &PostgresStore,
    source: &str,
    task: &Value,
    expected_base: Option<&str>,
) -> Fallible<String> {
    let agent = task["agent_id"].as_str().ok_or("the task names no agent")?;
    let _hold = crate::sources::hold_safe_mirror(Path::new(source))?;
    let git = |arguments: &[&str]| {
        crate::sources::git(&[&["--git-dir", source][..], arguments].concat())
            .map(|out| out.trim().to_string())
    };
    let main = git(&["rev-parse", "--verify", "refs/heads/main^{commit}"])?;
    // Read under this hold: `sources::main_blob` would take the mirror's lock again.
    let at_main = format!("{main}:{REGISTRY}");
    let main_registry: Option<FeatureRegistry> = git(&["cat-file", "-e", &at_main])
        .ok()
        .and_then(|_| git(&["cat-file", "blob", &at_main]).ok())
        .and_then(|text| serde_json::from_str(&text).ok());
    if main_registry.is_some() {
        let counts = coverage(source, &main, main_registry.as_ref())?;
        if counts.unassociated_wild + counts.stale_references + counts.invalid_relations == 0 {
            return Ok("skipped: main is already clean".into());
        }
    }
    let branch = format!("refs/heads/spawn/{agent}^{{commit}}");
    let commit = git(&["rev-parse", "--verify", &branch])?;
    if expected_base.is_some_and(|base| base != main)
        || git(&["merge-base", "--is-ancestor", &main, &commit]).is_err()
    {
        let was = expected_base.unwrap_or("?");
        return Err(format!(
            "stale: main moved from {was} to {main}; refusing to overwrite newer main"
        )
        .into());
    }
    let changed = git(&["diff", "--name-only", &main, &commit, "--"])?;
    if changed != REGISTRY {
        return Err(format!("main differs in [{changed}], not {REGISTRY} alone").into());
    }
    let text = git(&["cat-file", "blob", &format!("{commit}:{REGISTRY}")])?;
    let registry: FeatureRegistry = serde_json::from_str(&text)?;
    let counts = coverage(source, &commit, Some(&registry))?;
    let bad = counts.unassociated_wild + counts.stale_references + counts.invalid_relations;
    if registry.schema_version != SCHEMA_VERSION || bad > 0 {
        return Err(format!("{REGISTRY} there is not clean: {}", json!(counts)).into());
    }
    let tree = git(&["rev-parse", &format!("{commit}^{{tree}}")])?;
    let message = format!("feature map: land task {} ({REGISTRY})", task["id"]);
    let arguments = [&*tree, "-p", &main, "-p", &commit, "-m", &message];
    let landed = crate::integrate::commit_landing(source, &arguments)?;
    git(&["update-ref", "refs/heads/main", &landed, &main])?;
    store.source_moved(source, &main, &landed)?;
    Ok(format!("landed {REGISTRY} as {landed}"))
}

#[cfg(test)]
mod tests;

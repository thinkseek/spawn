//! The feature map's live snapshot (`mission_feature_maps`): each open Git
//! mission's registry and coverage at its local main, and a sync task when
//! main has none or one leaving files wild or stale. Run under `spawn
//! integrate`'s lock (I7). A head syncs once (I1), never beside a task in
//! flight (I2); clean resets the attempts (I3), [`MAX_ATTEMPTS`] alert and
//! stop (I4); nothing in scope (I5) or a halted, paused mission (I6) waits.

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

/// Sync each watched mission whose main moved or sync task is pending.
pub(crate) fn sync(store: &PostgresStore) {
    if let Err(error) = sync_all(store) {
        eprintln!("integrate: feature sync: {error}");
    }
}

fn sync_all(store: &PostgresStore) -> Fallible<()> {
    let rows = store.feature_map_rows()?;
    let mut due = Vec::new();
    for (source, missions) in watched_local_sources(store)? {
        let Ok(Some(head)) = read_local_main(&source) else {
            continue;
        };
        for id in missions {
            let row = &rows[id.to_string()];
            if row["head_commit"].as_str() != Some(head.as_str()) || row["sync_task"].is_i64() {
                due.push((id, source.clone()));
            }
        }
    }
    if due.is_empty() {
        return Ok(());
    }
    let (missions, blockers) = (store.feature_missions()?, store.mission_blockers()?);
    let by_id = |list: &Value, id: i64| -> Option<Value> {
        list.as_array()?.iter().find(|row| row["id"] == id).cloned()
    };
    for (id, source) in due {
        let Some(mission) = by_id(&missions, id).filter(|m| m["sources"][0] == source) else {
            continue;
        };
        let blocked =
            by_id(&blockers, id).is_some_and(|b| b["halt"].is_object() || b["paused"].is_object());
        if let Err(error) = sync_mission(store, &mission, &source, &rows[id.to_string()], blocked) {
            eprintln!("integrate: feature sync: mission {id}: {error}");
        }
    }
    Ok(())
}

/// Land a mission's accepted sync task when it has no gate (a gated one
/// lands through its gate), snapshot a new main, and dispatch when due.
fn sync_mission(
    store: &PostgresStore,
    mission: &Value,
    source: &str,
    row: &Value,
    blocked: bool,
) -> Fallible<()> {
    let id = mission["id"].as_i64().unwrap_or_default();
    let gated = !mission["gate"].is_null();
    let attempts = i32::try_from(row["sync_attempts"].as_i64().unwrap_or(0))?;
    let synced = row["sync_commit"].as_str();
    let tasks = mission["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let pending = tasks.iter().find(|t| t["id"] == row["sync_task"]);
    // In flight until landed or cancelled; accepted work waits only for a gate.
    let status = pending.map(|t| t["state"].as_str().unwrap_or("cancelled"));
    let in_flight = !matches!(status, None | Some("landed" | "cancelled" | "accepted"))
        || gated && status == Some("accepted");
    if let Some(task) = pending.filter(|_| !blocked) {
        if !gated && task["state"] == "accepted" {
            let said = land(source, task).unwrap_or_else(|why| format!("not landed: {why}"));
            println!("integrate: feature sync: task {}: {said}", task["id"]);
        }
        if !in_flight {
            store.feature_map_sync_mark(id, synced, None, attempts)?;
        }
    }
    let Some(head) = read_local_main(source)? else {
        return Ok(());
    };
    if row["head_commit"].as_str() == Some(head.as_str()) {
        return Ok(());
    }
    let found = crate::sources::main_blob(Path::new(source), REGISTRY)?;
    let parsed = found.as_deref().and_then(|t| serde_json::from_str(t).ok());
    let counts = coverage(source, &head, parsed.as_ref())?;
    let clean = parsed.is_some() && counts.unassociated_wild == 0 && counts.stale_references == 0;
    let text = found.as_deref();
    store.feature_map_upsert(id, &head, REGISTRY, text, &json!(counts), clean)?;
    let own_map = mission.pointer("/objectives/features").is_some();
    if clean || counts.in_scope == 0 || blocked || own_map || synced == Some(&head) || in_flight {
        return Ok(());
    }
    if attempts >= MAX_ATTEMPTS {
        let alert = json!({"type": "alert.fired", "kind": "feature_map_sync_stuck",
            "key": format!("feature_map_sync:{id}:{}", synced.unwrap_or(&head)),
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
    let flags = format!("--mission {id} --kind ephemeral --worker feature-map-sync --brief");
    let mut arguments: Vec<String> = flags.split(' ').map(str::to_string).collect();
    arguments.push(brief);
    let flags = crate::Flags::parse(&arguments)?;
    let answer = crate::missions::assign_with_reader(store, &flags, &mut std::io::empty())?;
    let task = answer["task"].as_i64().ok_or("task assign named no task")?;
    println!("integrate: feature sync: mission {id}: task {task} syncs {REGISTRY} at {head}");
    store.feature_map_sync_mark(id, Some(&head), Some(task), attempts + 1)?;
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
    };
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    Ok(scan_coverage(registry.unwrap_or(&generic), &inventory, now).counts)
}

/// Land an ungated mission's accepted sync `task`, fail-closed: only a branch
/// changing the registry alone to one clean at it, merged onto main by CAS.
fn land(source: &str, task: &Value) -> Fallible<String> {
    let agent = task["agent_id"].as_str().ok_or("the task names no agent")?;
    let _hold = crate::sources::hold_safe_mirror(Path::new(source))?;
    let git = |arguments: &[&str]| {
        crate::sources::git(&[&["--git-dir", source][..], arguments].concat())
            .map(|out| out.trim().to_string())
    };
    let main = git(&["rev-parse", "--verify", "refs/heads/main^{commit}"])?;
    let branch = format!("refs/heads/spawn/{agent}^{{commit}}");
    let commit = git(&["rev-parse", "--verify", &branch])?;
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
    Ok(format!("landed {REGISTRY} as {landed}"))
}

#[cfg(test)]
mod tests;

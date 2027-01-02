//! Live `mission_feature_maps` snapshots and sync-task dispatch (invariants I1–I8).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::feature_coverage::{
    BoundaryPolicy, FeatureRegistry, InventoryEntry, SCHEMA_VERSION, ScanCounts, ScanReport,
    scan_coverage,
};
use spawn_postgres::{FeatureMapUpsert, PostgresStore};

use crate::dispatch::digest::{read_local_main, watched_local_sources};
use crate::feature_inventory::DEFAULT_REGISTRY_REL as REGISTRY;

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

const MAX_ATTEMPTS: i32 = 3;
const STUCK_ALERT_KIND: &str = "feature_map_sync_stuck";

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
        by_source.entry(source).or_default().push((
            mission.clone(),
            rows[id.to_string()].clone(),
            blocked,
        ));
    }
    for (source, members) in by_source {
        if let Err(error) = sync_source(store, source, &members) {
            eprintln!("integrate: feature sync: {source}: {error}");
        }
    }
    Ok(())
}

enum PendingSync<'a> {
    None,
    Settled(&'a Value),
    InFlight(&'a Value),
}

impl<'a> PendingSync<'a> {
    const fn task(&self) -> Option<&'a Value> {
        match *self {
            Self::None => None,
            Self::Settled(t) | Self::InFlight(t) => Some(t),
        }
    }

    const fn is_in_flight(&self) -> bool {
        matches!(self, Self::InFlight(_))
    }
}

struct Member<'a> {
    id: i64,
    mission: &'a Value,
    row: &'a Value,
    blocked: bool,
    gated: bool,
    pending: PendingSync<'a>,
}

fn sync_source(
    store: &PostgresStore,
    source: &str,
    members: &[(Value, Value, bool)],
) -> Fallible<()> {
    let members: Vec<Member> = members.iter().map(|(m, r, b)| member(m, r, *b)).collect();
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
        for m in members
            .iter()
            .filter(|m| m.row["sync_attempts"].as_i64() == Some(0))
        {
            clear_stuck_alerts(store, m.id, &head)?;
        }
        return Ok(());
    }
    let found = crate::sources::main_blob(Path::new(source), REGISTRY)?;
    let parsed = found.as_deref().and_then(|t| serde_json::from_str(t).ok());
    let scan = coverage(source, &head, parsed.as_ref())?;
    let clean = parsed.is_some_and(|r| r.schema_version == SCHEMA_VERSION) && scan.is_clean();
    let counts = scan.counts;
    for (m, dir) in due {
        let backlog = dir
            .as_deref()
            .map(|d| backlog_snapshot(source, d))
            .transpose()?;
        store.feature_map_upsert(&FeatureMapUpsert {
            mission: m.id,
            head: &head,
            path: REGISTRY,
            registry: found.as_deref(),
            counts: &json!(counts),
            clean,
            backlog: backlog.as_ref(),
        })?;
        if clean {
            clear_stuck_alerts(store, m.id, &head)?;
        }
    }
    let in_flight = members.iter().any(|m| m.pending.is_in_flight());
    let synced_head = members
        .iter()
        .any(|m| m.row["sync_commit"].as_str() == Some(&head));
    let owner = members.iter().find(|m| {
        !m.blocked
            && owns_source_map(m.mission)
            && !own_map(m.mission)
            && (m.gated || !source_has_gated)
    });
    match owner {
        Some(owner) if !clean && counts.in_scope > 0 && !in_flight && !synced_head => {
            dispatch(store, owner, &head, &counts)
        }
        _ => Ok(()),
    }
}

fn member<'a>(mission: &'a Value, row: &'a Value, blocked: bool) -> Member<'a> {
    let gated = !mission["gate"].is_null();
    let tasks = mission["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let pending = match tasks.iter().find(|t| t["id"] == row["sync_task"]) {
        None => PendingSync::None,
        Some(task) => {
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
    Member {
        id: mission["id"].as_i64().unwrap_or_default(),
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

fn own_map(mission: &Value) -> bool {
    mission["objectives"]["features"]
        .as_str()
        .is_some_and(|f| !Path::new(f).ends_with(REGISTRY))
}

fn owns_source_map(mission: &Value) -> bool {
    let Some(backlog) = mission["objectives"]["backlog"].as_str() else {
        return true;
    };
    !Path::new(backlog).is_absolute()
        || mission["objectives"]["features"]
            .as_str()
            .is_some_and(|f| Path::new(f).ends_with(REGISTRY))
}

fn relative_backlog(mission: &Value) -> Option<String> {
    let backlog = mission["objectives"]["backlog"].as_str()?;
    (!Path::new(backlog).is_absolute())
        .then(|| crate::objectives::mirror_directory(backlog).ok())
        .flatten()
}

fn backlog_snapshot(source: &str, dir: &str) -> Fallible<Value> {
    let files: Vec<Value> = crate::sources::main_blobs(Path::new(source), dir, ".json")?
        .into_iter()
        .map(|(path, text)| json!({"path": path, "text": text}))
        .collect();
    Ok(json!({"path": dir, "files": files}))
}

fn clear_stuck_alerts(store: &PostgresStore, mission: i64, head: &str) -> Fallible<()> {
    let prefix = format!("feature_map_sync:{mission}:");
    for row in store.open_alert_rows_of(&[STUCK_ALERT_KIND])? {
        let key = row["key"].as_str().unwrap_or_default();
        if !key.starts_with(&prefix) {
            continue;
        }
        let subject = row["subject"].as_str().unwrap_or_default();
        let rec = json!({
            "type": "alert.cleared",
            "key": key,
            "kind": STUCK_ALERT_KIND,
            "subject": subject,
            "evidence": {"head": head, "reason": "registry clean"},
        });
        match store.alert_record(&rec) {
            Ok(_) => println!("integrate: feature sync: cleared {key} (registry clean)"),
            Err(e) if e.to_string().contains("is not open") => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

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
        let alert = json!({"type": "alert.fired", "kind": STUCK_ALERT_KIND,
            "key": format!("feature_map_sync:{id}:{}", synced.unwrap_or(head)),
            "subject": format!("mission #{id}"), "text": format!("mission {id}: {REGISTRY} is \
                still not clean at {head} after {attempts} sync tasks; none is dispatched")});
        return match store.alert_record(&alert) {
            Err(e) if !e.to_string().contains("was already fired") => Err(e.into()),
            _ => Ok(()),
        };
    }
    let (wild, stale) = (counts.unassociated_wild, counts.stale_references);
    let brief = format!(
        "Generate or update {REGISTRY} with schema v{SCHEMA_VERSION}, no orphan or invalid relations, and ensure every in-scope file belongs to a feature (now \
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

fn coverage(source: &str, head: &str, registry: Option<&FeatureRegistry>) -> Fallible<ScanReport> {
    let listed = crate::sources::git(&["--git-dir", source, "ls-tree", "-r", "-l", "-z", head])?;
    let inventory: Vec<InventoryEntry> = listed
        .split('\0')
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let fields: Vec<&str> = meta.split_whitespace().collect();
            (fields.get(1) == Some(&"blob")).then(|| InventoryEntry {
                path: path.to_string(),
                tracked: true,
                size_bytes: fields.get(3).map_or(0, |s| s.parse().unwrap_or(0)),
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
    Ok(scan_coverage(registry.unwrap_or(&generic), &inventory, now))
}

fn land(
    store: &PostgresStore,
    source: &str,
    task: &Value,
    expected_base: Option<&str>,
) -> Fallible<String> {
    let agent = task["agent_id"].as_str().ok_or("the task names no agent")?;
    let _hold = crate::sources::hold_safe_mirror(Path::new(source))?;
    let git = |args: &[&str]| {
        crate::sources::git(&[&["--git-dir", source][..], args].concat())
            .map(|out| out.trim().to_string())
    };
    let main = git(&["rev-parse", "--verify", "refs/heads/main^{commit}"])?;
    let at_main = format!("{main}:{REGISTRY}");
    let main_reg: Option<FeatureRegistry> = git(&["cat-file", "-e", &at_main])
        .ok()
        .and_then(|_| git(&["cat-file", "blob", &at_main]).ok())
        .and_then(|t| serde_json::from_str(&t).ok());
    if main_reg
        .as_ref()
        .is_some_and(|r| r.schema_version == SCHEMA_VERSION)
        && coverage(source, &main, main_reg.as_ref())?.is_clean()
    {
        return Ok("skipped: main is already clean".into());
    }
    let commit = git(&[
        "rev-parse",
        "--verify",
        &format!("refs/heads/spawn/{agent}^{{commit}}"),
    ])?;
    if expected_base.is_some_and(|b| b != main)
        || git(&["merge-base", "--is-ancestor", &main, &commit]).is_err()
    {
        return Err(format!(
            "stale: main moved from {} to {main}; refusing to overwrite newer main",
            expected_base.unwrap_or("?")
        )
        .into());
    }
    let changed = git(&["diff", "--name-only", &main, &commit, "--"])?;
    if changed != REGISTRY {
        return Err(format!("main differs in [{changed}], not {REGISTRY} alone").into());
    }
    let text = git(&["cat-file", "blob", &format!("{commit}:{REGISTRY}")])?;
    let registry: FeatureRegistry = serde_json::from_str(&text)?;
    let scan = coverage(source, &commit, Some(&registry))?;
    if registry.schema_version != SCHEMA_VERSION || !scan.is_clean() {
        return Err(format!("{REGISTRY} there is not clean: {}", json!(scan.counts)).into());
    }
    let tree = git(&["rev-parse", &format!("{commit}^{{tree}}")])?;
    let message = format!("feature map: land task {} ({REGISTRY})", task["id"]);
    let landed = crate::integrate::commit_landing(
        source,
        &[&*tree, "-p", &main, "-p", &commit, "-m", &message],
    )?;
    git(&["update-ref", "refs/heads/main", &landed, &main])?;
    store.source_moved(source, &main, &landed)?;
    Ok(format!("landed {REGISTRY} as {landed}"))
}

#[cfg(test)]
mod tests;

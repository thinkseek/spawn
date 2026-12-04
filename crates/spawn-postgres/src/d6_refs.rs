//! D6 Phase 4 Step 1 (`#113` Fine Item 7.2): PostgreSQL CAS snapshot ledger,
//! atomic ref CAS (`spawn_refs`), append-only ref history (`spawn_ref_log`),
//! and cluster identity for `spawn-cas` GC fencing.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use postgres::Row;
use serde::{Deserialize, Serialize};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Classification of a ref row in `spawn_refs` and `spawn_ref_log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    /// Protected project main line; advances only via [`PostgresStore::land_main_ref`].
    Main,
    /// Task or feature branch.
    Branch,
    /// Background WIP flush ref (`wip/<branch>`).
    Wip,
    /// Immutable tag ref.
    Tag,
}

impl RefKind {
    /// Wire/database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Branch => "branch",
            Self::Wip => "wip",
            Self::Tag => "tag",
        }
    }
}

impl fmt::Display for RefKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for RefKind {
    type Err = StoreError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "main" => Ok(Self::Main),
            "branch" => Ok(Self::Branch),
            "wip" => Ok(Self::Wip),
            "tag" => Ok(Self::Tag),
            other => Err(StoreError::Backend(format!("unknown RefKind: {other:?}"))),
        }
    }
}

/// Reachability lifecycle state of a `spawn_snapshots` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotState {
    /// Snapshot metadata is active and its objects are eligible for retention.
    Live,
    /// Snapshot was unreachable and its CAS objects were garbage-collected.
    Collected,
}

impl SnapshotState {
    /// Wire/database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Collected => "collected",
        }
    }
}

impl fmt::Display for SnapshotState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SnapshotState {
    type Err = StoreError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "live" => Ok(Self::Live),
            "collected" => Ok(Self::Collected),
            other => Err(StoreError::Backend(format!(
                "unknown SnapshotState: {other:?}"
            ))),
        }
    }
}

/// A row in `spawn_snapshots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRow {
    /// Canonical `sha256:<64 hex>` snapshot digest.
    pub id: String,
    /// Deterministic 40-hex projected Git commit OID.
    pub git_oid: String,
    /// Root `spawn-tree-v1` `sha256:<64 hex>` digest.
    pub tree: String,
    /// Parent snapshot `sha256:<64 hex>` digests in first-parent order.
    pub parents: Vec<String>,
    /// The project whose import recorded this content. The row is shared
    /// storage: it grants nothing, and each caller is authorized against
    /// its own project (refs, source history, task binding).
    pub project: String,
    /// Lifecycle state (`live` or `collected`).
    pub state: SnapshotState,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
}

/// A row in `spawn_refs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefRow {
    /// Project name.
    pub project: String,
    /// Reference name (e.g. `main`, `branch/foo`, `wip/foo`).
    pub name: String,
    /// Ref classification (`main`, `branch`, `wip`, `tag`).
    pub kind: RefKind,
    /// Target `spawn_snapshots.id` (`sha256:<64 hex>`).
    pub snapshot: String,
    /// Last update timestamp in Unix epoch milliseconds.
    pub updated_at_ms: i64,
}

/// A row in the append-only `spawn_ref_log` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefLogRow {
    /// Monotonic log sequence number.
    pub seq: i64,
    /// Project name.
    pub project: String,
    /// Reference name.
    pub name: String,
    /// Ref classification (`main`, `branch`, `wip`, `tag`).
    pub kind: RefKind,
    /// Previous snapshot (`None` when the ref was newly created).
    pub old_snapshot: Option<String>,
    /// New snapshot (`sha256:<64 hex>`).
    pub new_snapshot: String,
    /// Human/system transition reason.
    pub reason: String,
    /// Transition timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
}

/// Live PostgreSQL cluster/database/schema identity used to verify `spawn-cas`
/// GC fencing before any persistent garbage collection pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbIdentity {
    /// Cluster `system_identifier` from `pg_control_system()`.
    pub db_system_id: String,
    /// Database `oid` from `pg_database` for `current_database()`.
    pub db_oid: u32,
    /// Active schema name from `current_schema()`.
    pub schema_name: String,
}

const SNAPSHOT_COLUMNS: &str = "id, git_oid, tree, parents, project, state, created_at_ms";

/// Rows per statement in [`PostgresStore::record_snapshots`]: one round trip
/// carries a thousand rows, and an import of any size costs one per thousand.
const SNAPSHOT_RECORD_CHUNK: usize = 1_000;

/// One chunk of [`PostgresStore::record_snapshots`]: `$1` is the chunk's rows
/// as a `jsonb` array, answered one canonical id per row in input order.
const RECORD_SNAPSHOTS_SQL: &str = "select spawn_snapshot_record(
            item.value ->> 'id',
            item.value ->> 'git_oid',
            item.value ->> 'tree',
            coalesce((select array_agg(parent)
                        from jsonb_array_elements_text(item.value -> 'parents') as parent),
                     '{}'::text[]),
            item.value ->> 'project',
            (item.value ->> 'created_at_ms')::bigint)
   from jsonb_array_elements($1::jsonb) with ordinality as item(value, ord)
  order by item.ord";

/// One row of [`PostgresStore::record_snapshots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecordRow {
    /// Canonical `sha256:<64 hex>` snapshot digest.
    pub id: String,
    /// Deterministic 40-hex projected Git commit OID.
    pub git_oid: String,
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: String,
    /// Parent snapshot digests in Git first-parent order.
    pub parents: Vec<String>,
    /// The project whose import records the row.
    pub project: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
}

fn snapshot_row(row: &Row) -> Result<SnapshotRow, StoreError> {
    Ok(SnapshotRow {
        id: row.get(0),
        git_oid: row.get(1),
        tree: row.get(2),
        parents: row.get(3),
        project: row.get(4),
        state: row.get::<_, String>(5).parse()?,
        created_at_ms: row.get(6),
    })
}

fn ref_row(row: &Row) -> Result<RefRow, StoreError> {
    Ok(RefRow {
        project: row.get(0),
        name: row.get(1),
        kind: row.get::<_, String>(2).parse()?,
        snapshot: row.get(3),
        updated_at_ms: row.get(4),
    })
}

fn ref_log_row(row: &Row) -> Result<RefLogRow, StoreError> {
    Ok(RefLogRow {
        seq: row.get(0),
        project: row.get(1),
        name: row.get(2),
        kind: row.get::<_, String>(3).parse()?,
        old_snapshot: row.get(4),
        new_snapshot: row.get(5),
        reason: row.get(6),
        at_ms: row.get(7),
    })
}

impl PostgresStore {
    /// Idempotently record a D6 CAS snapshot row (`spawn_snapshot_record`, owner only).
    ///
    /// Returns `id` on insert or identical replay, the canonical id when the
    /// same content is recorded already (by any project: a row's `project` is
    /// the first writer's), or an error (`23505`) if `id` already exists with
    /// different content or `git_oid` collides.
    pub fn record_snapshot(
        &self,
        id: &str,
        git_oid: &str,
        tree: &str,
        parents: &[String],
        project: &str,
        created_at_ms: i64,
    ) -> Result<String, StoreError> {
        Ok(self
            .query_one(
                "select spawn_snapshot_record($1, $2, $3, $4, $5, $6)",
                &[&id, &git_oid, &tree, &parents, &project, &created_at_ms],
            )?
            .get(0))
    }

    /// Fetch a snapshot row by its canonical `sha256:<64 hex>` digest.
    pub fn get_snapshot(&self, id: &str) -> Result<Option<SnapshotRow>, StoreError> {
        self.query_opt(
            &format!("select {SNAPSHOT_COLUMNS} from spawn_snapshots where id = $1"),
            &[&id],
        )?
        .as_ref()
        .map(snapshot_row)
        .transpose()
    }

    /// Fetch a snapshot row by its projected 40-hex Git commit OID.
    pub fn get_snapshot_by_oid(&self, git_oid: &str) -> Result<Option<SnapshotRow>, StoreError> {
        self.query_opt(
            &format!("select {SNAPSHOT_COLUMNS} from spawn_snapshots where git_oid = $1"),
            &[&git_oid],
        )?
        .as_ref()
        .map(snapshot_row)
        .transpose()
    }

    /// Fetch the snapshot rows among `git_oids`, in one query.
    ///
    /// An import uses this for its whole commit list. A projected Git OID
    /// names the content, and a snapshot is recorded once however many
    /// projects' refs name it: a row recorded while importing another
    /// project is the same snapshot, not that project's private one.
    pub fn snapshots_by_oids(&self, git_oids: &[String]) -> Result<Vec<SnapshotRow>, StoreError> {
        self.query(
            &format!("select {SNAPSHOT_COLUMNS} from spawn_snapshots where git_oid = any($1)"),
            &[&git_oids],
        )?
        .iter()
        .map(snapshot_row)
        .collect()
    }

    /// Fetch the snapshot rows whose canonical ids are among `ids`, in one
    /// query. An empty slice returns no rows without a round trip.
    ///
    /// This is the batch counterpart of [`PostgresStore::get_snapshot`]: a
    /// level of the D6 graph (or a whole topo order) is read in a single
    /// statement instead of one round trip per snapshot.
    pub fn snapshots_by_ids(&self, ids: &[String]) -> Result<Vec<SnapshotRow>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.query(
            &format!("select {SNAPSHOT_COLUMNS} from spawn_snapshots where id = any($1)"),
            &[&ids],
        )?
        .iter()
        .map(snapshot_row)
        .collect()
    }

    /// Whether `target` is one of `roots` or reachable from any root by
    /// following snapshot `parents`, in one recursive CTE.
    ///
    /// The walk's working set is a single `id` column with `UNION` (never
    /// `UNION ALL` and never a depth column): `UNION` deduplicates visited
    /// ids, so merge diamonds do not fan out exponentially and cycles
    /// terminate. A root equal to `target` is answered without a walk. An
    /// empty root set is `false`. Parent digests that have no row are still
    /// traversed as ids (they simply join no `spawn_snapshots` row).
    pub fn snapshot_reaches(&self, roots: &[String], target: &str) -> Result<bool, StoreError> {
        if roots.is_empty() {
            return Ok(false);
        }
        if roots.iter().any(|root| root == target) {
            return Ok(true);
        }
        let rows = self.query(
            "with recursive walk(id) as (
                 select unnest($1::text[])
                 union
                 select p
                 from walk w
                 join spawn_snapshots s on s.id = w.id
                 cross join lateral unnest(s.parents) as p
             )
             select exists (select 1 from walk where id = $2) as reaches",
            &[&roots, &target],
        )?;
        Ok(rows.first().is_some_and(|row| row.get::<_, bool>(0)))
    }

    /// Every digest in the transitive parent closure of `roots`, including
    /// the roots themselves and parent digests that lack a snapshot row
    /// (dangling references). One recursive CTE with `UNION` dedup.
    ///
    /// An empty root set yields an empty vector.
    pub fn reachable_snapshots(&self, roots: &[String]) -> Result<Vec<String>, StoreError> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .query(
                "with recursive walk(id) as (
                     select unnest($1::text[])
                     union
                     select p
                     from walk w
                     join spawn_snapshots s on s.id = w.id
                     cross join lateral unnest(s.parents) as p
                 )
                 select id from walk",
                &[&roots],
            )?
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect())
    }

    /// The snapshot rows for every id in the transitive parent closure of
    /// `roots` that has a row in `spawn_snapshots`. One recursive CTE plus
    /// a join back to the table; dangling parent digests are absent from the
    /// result (use [`PostgresStore::reachable_snapshots`] for the full id
    /// closure).
    ///
    /// An empty root set yields an empty vector.
    pub fn reachable_snapshot_rows(
        &self,
        roots: &[String],
    ) -> Result<Vec<SnapshotRow>, StoreError> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "with recursive walk(id) as (
                 select unnest($1::text[])
                 union
                 select p
                 from walk w
                 join spawn_snapshots s on s.id = w.id
                 cross join lateral unnest(s.parents) as p
             )
             select s.{SNAPSHOT_COLUMNS}
             from spawn_snapshots s
             join walk w on w.id = s.id"
        );
        self.query(&sql, &[&roots])?
            .iter()
            .map(snapshot_row)
            .collect()
    }

    /// Idempotently record `rows`, up to [`SNAPSHOT_RECORD_CHUNK`] per
    /// statement (`spawn_snapshot_record`, owner only), all in one
    /// transaction, returning each row's canonical id in the input order.
    ///
    /// Exactly the single [`PostgresStore::record_snapshot`] semantics, with
    /// the same `23505` refusal for a row whose content conflicts: one
    /// statement records a whole chunk, so an import never pays a round trip
    /// per commit. All of `rows` or none: a row answered under another id
    /// (its Git commit recorded already, by a native `spawn-commit-v2` or a
    /// concurrent writer) that another row of `rows` names as its parent
    /// refuses the batch (`Rejected`) and rolls every chunk back, since that
    /// child would record a parent digest that is no row.
    pub fn record_snapshots(&self, rows: &[SnapshotRecordRow]) -> Result<Vec<String>, StoreError> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let payloads = rows
            .chunks(SNAPSHOT_RECORD_CHUNK)
            .map(|chunk| {
                serde_json::to_value(chunk)
                    .map_err(|error| StoreError::Rejected(format!("snapshot rows: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let parents: HashSet<&str> = rows
            .iter()
            .flat_map(|row| row.parents.iter().map(String::as_str))
            .collect();
        // A refusal is the inner `Err`: returning it drops the transaction
        // uncommitted, which rolls back every chunk run so far. A stale
        // statement is the outer one: the transaction is dropped the same
        // way, and `with_statement` prepares again and runs the whole batch
        // once more.
        self.with_statement(
            &mut self.lock(),
            RECORD_SNAPSHOTS_SQL,
            |client, statement| {
                let mut transaction = client.transaction()?;
                let mut ids = Vec::with_capacity(rows.len());
                for (chunk, payload) in rows.chunks(SNAPSHOT_RECORD_CHUNK).zip(&payloads) {
                    let answered = transaction.query(statement, &[payload])?;
                    if answered.len() != chunk.len() {
                        return Ok(Err(format!(
                            "snapshot rows: {} ids answered for {} rows",
                            answered.len(),
                            chunk.len()
                        )));
                    }
                    for (row, answer) in chunk.iter().zip(&answered) {
                        let id: String = answer.get(0);
                        if id != row.id && parents.contains(row.id.as_str()) {
                            let child = rows
                                .iter()
                                .find(|child| child.parents.contains(&row.id))
                                .map_or("", |child| child.id.as_str());
                            return Ok(Err(format!(
                                "snapshot {child} names parent {}, which is recorded as {id} \
                                 (git_oid {}); no row of the batch is recorded",
                                row.id, row.git_oid
                            )));
                        }
                        ids.push(id);
                    }
                }
                transaction.commit()?;
                Ok(Ok(ids))
            },
        )?
        .map_err(StoreError::Rejected)
    }

    /// Atomically compare-and-swap a non-main ref (`branch`, `wip`, `tag`) and
    /// append a `spawn_ref_log` entry (`spawn_ref_cas`, owner only).
    ///
    /// Refuses `RefKind::Main` (`StoreError::Rejected`). Returns the appended
    /// `spawn_ref_log.seq`.
    pub fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: RefKind,
        expected: Option<&str>,
        new_snapshot: &str,
        reason: &str,
    ) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_ref_cas($1, $2, $3, $4, $5, $6)",
                &[
                    &project,
                    &name,
                    &kind.as_str(),
                    &expected,
                    &new_snapshot,
                    &reason,
                ],
            )?
            .get(0))
    }

    /// Atomically advance or bootstrap a `kind = 'main'` ref (`spawn_ref_land_main`,
    /// owner only) and append a `spawn_ref_log` entry.
    ///
    /// Bootstrapping (`expected_base == None`) requires `task_id == None` and an
    /// absent ref; advancing from `expected_base` requires a `landing` task
    /// whose candidate is `new_snapshot`'s commit, with an accepted
    /// `task.gated` verdict bound to `project` ([`Self::task_landing_bound`]),
    /// and a new main that descends from both `expected_base` and the task's
    /// base. Returns the appended `spawn_ref_log.seq`.
    pub fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&str>,
        new_snapshot: &str,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_ref_land_main($1, $2, $3, $4, $5, $6)",
                &[
                    &project,
                    &name,
                    &expected_base,
                    &new_snapshot,
                    &task_id,
                    &reason,
                ],
            )?
            .get(0))
    }

    /// Whether task `task_id` is `landing` on an accepted gate verdict bound
    /// to `project` (`spawn_task_landing_bound`, owner only): the one
    /// authorization [`Self::land_main_ref`] advances a main by, asked before
    /// a landing moves Git main so that it never pushes a landing whose D6
    /// advance would be refused.
    pub fn task_landing_bound(&self, project: &str, task_id: i64) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select spawn_task_landing_bound($1, $2)",
                &[&project, &task_id],
            )?
            .get(0))
    }

    /// Retire all live `spawn_refs` rows for `project` when rolling back from
    /// D6 back to Git (`spawn_ref_retire_project`, owner only), appending
    /// immutable audit rows to `spawn_ref_log`.
    ///
    /// Preserves `spawn_snapshots` and `spawn_ref_log`, leaves other projects
    /// untouched, and returns the number of retired ref rows.
    pub fn retire_project_refs(&self, project: &str, reason: &str) -> Result<i32, StoreError> {
        Ok(self
            .query_one(
                "select spawn_ref_retire_project($1, $2)",
                &[&project, &reason],
            )?
            .get(0))
    }

    /// List live refs in `spawn_refs`, optionally filtered to one `project`.
    pub fn list_refs(&self, project: Option<&str>) -> Result<Vec<RefRow>, StoreError> {
        let rows = match project {
            Some(project) => self.query(
                "select project, name, kind, snapshot, updated_at_ms
                   from spawn_refs
                  where project = $1
                  order by project, name",
                &[&project],
            )?,
            None => self.query(
                "select project, name, kind, snapshot, updated_at_ms
                   from spawn_refs
                  order by project, name",
                &[],
            )?,
        };
        rows.iter().map(ref_row).collect()
    }

    /// List every project with a live ref or a recorded snapshot.
    pub fn list_d6_projects(&self) -> Result<Vec<String>, StoreError> {
        let rows = self.query(
            "select distinct project from spawn_refs \
             union \
             select distinct project from spawn_snapshots \
             order by project",
            &[],
        )?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// List every non-null digest column of every durable remote checkpoint
    /// (`snapshot_digest`, `tree_digest`, `parent_snapshot_digest`,
    /// `context_bundle_digest`, `transcript_tail_digest`) as GC blob roots.
    ///
    /// PR#399 R2 P1 #2: the checkpoint transaction also records a
    /// `remote-ckpt/<job>` wip ref naming the snapshot, which makes the
    /// snapshot/tree/file graph reachable through the ordinary ref roots;
    /// these extra roots additionally pin the recovery bundle/tail blobs and
    /// every lineage digest defensively. The caller parses each string as a
    /// [`spawn_cas::Digest`]; the columns' `sha256:` CHECK constraints make
    /// every value canonical.
    pub fn list_remote_checkpoint_gc_roots(&self) -> Result<Vec<String>, StoreError> {
        let rows = self.query(
            "select snapshot_digest, tree_digest, parent_snapshot_digest, \
                    context_bundle_digest, transcript_tail_digest \
               from spawn_remote_checkpoints",
            &[],
        )?;
        let mut roots = Vec::new();
        for row in &rows {
            for index in 0..5usize {
                if let Some(digest) = row.get::<_, Option<String>>(index) {
                    roots.push(digest);
                }
            }
        }
        Ok(roots)
    }

    /// Typed variant of [`Self::list_remote_checkpoint_gc_roots`] (PR#399
    /// R3 F2a): classifies the five digest columns by how the GC reachability
    /// walk must expand them, in select order
    /// `[snapshot_digest(0), tree_digest(1), parent_snapshot_digest(2),
    /// context_bundle_digest(3), transcript_tail_digest(4)]`:
    ///
    /// - columns 0 and 2 → [`spawn_cas::ExtraGcRoots::snapshots`] (seed the
    ///   commit queue: tree + first-parent chain);
    /// - column 1 → [`spawn_cas::ExtraGcRoots::trees`] (seed the tree queue);
    /// - columns 3 and 4 → [`spawn_cas::ExtraGcRoots::blobs`] (standalone
    ///   chunked blob roots).
    ///
    /// This keeps Turn 1's nested tree/file/chunk graph alive after the
    /// `remote-ckpt/<job>` wip ref moves to a Turn 2 snapshot.
    pub fn list_remote_checkpoint_gc_roots_typed(
        &self,
    ) -> Result<spawn_cas::ExtraGcRoots, StoreError> {
        let rows = self.query(
            "select snapshot_digest, tree_digest, parent_snapshot_digest, \
                    context_bundle_digest, transcript_tail_digest \
               from spawn_remote_checkpoints",
            &[],
        )?;
        let mut extra = spawn_cas::ExtraGcRoots::default();
        let parse_col =
            |row: &Row, index: usize| -> Result<Option<spawn_cas::Digest>, StoreError> {
                let Some(text) = row.get::<_, Option<String>>(index) else {
                    return Ok(None);
                };
                spawn_cas::Digest::parse(&text).map(Some).map_err(|error| {
                    StoreError::Backend(format!("invalid checkpoint digest {text:?}: {error}"))
                })
            };
        for row in &rows {
            if let Some(digest) = parse_col(row, 0)? {
                extra.snapshots.push(digest);
            }
            if let Some(digest) = parse_col(row, 1)? {
                extra.trees.push(digest);
            }
            if let Some(digest) = parse_col(row, 2)? {
                extra.snapshots.push(digest);
            }
            if let Some(digest) = parse_col(row, 3)? {
                extra.blobs.push(digest);
            }
            if let Some(digest) = parse_col(row, 4)? {
                extra.blobs.push(digest);
            }
        }
        Ok(extra)
    }

    /// List `spawn_ref_log` entries strictly after `after_seq`, ascending by `seq`.
    pub fn list_ref_log_after(&self, after_seq: i64) -> Result<Vec<RefLogRow>, StoreError> {
        self.query(
            "select seq, project, name, kind, old_snapshot, new_snapshot, reason, at_ms
               from spawn_ref_log
              where seq > $1
              order by seq",
            &[&after_seq],
        )?
        .iter()
        .map(ref_log_row)
        .collect()
    }

    /// Return the highest committed `spawn_ref_log.seq`, or `0` when empty.
    pub fn latest_ref_log_seq(&self) -> Result<u64, StoreError> {
        let latest: i64 = self
            .query_one("select coalesce(max(seq), 0) from spawn_ref_log", &[])?
            .get(0);
        u64::try_from(latest)
            .map_err(|_| StoreError::Backend(format!("negative spawn_ref_log seq: {latest}")))
    }

    /// Mark unreferenced `live` snapshots as `collected`
    /// (`spawn_snapshot_mark_collected`, owner only). Returns the updated row count.
    pub fn mark_snapshots_collected(&self, ids: &[String]) -> Result<i32, StoreError> {
        if ids.is_empty() {
            return Ok(0);
        }
        Ok(self
            .query_one("select spawn_snapshot_mark_collected($1)", &[&ids])?
            .get(0))
    }

    /// Read the live PostgreSQL cluster, database OID, and active schema identity
    /// for `spawn-cas` GC fencing.
    pub fn database_identity(&self) -> Result<DbIdentity, StoreError> {
        let row = self.query_one(
            "select (select system_identifier::text from pg_control_system()),
                    (select oid::bigint from pg_database where datname = current_database()),
                    current_schema()::text",
            &[],
        )?;
        let db_system_id: String = row.get(0);
        let oid_raw: i64 = row.get(1);
        let db_oid = u32::try_from(oid_raw)
            .map_err(|_| StoreError::Backend(format!("invalid pg_database oid: {oid_raw}")))?;
        let schema_name: Option<String> = row.get(2);
        let schema_name = schema_name
            .ok_or_else(|| StoreError::Backend("current_schema() returned null".to_string()))?;
        Ok(DbIdentity {
            db_system_id,
            db_oid,
            schema_name,
        })
    }
}

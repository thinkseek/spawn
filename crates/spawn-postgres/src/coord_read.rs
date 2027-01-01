//! Coordination records, context bundles, and verified task chain evidence reads.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;
use spawn_core::coord::{
    BaseRef, Canonical, CoordError, DecisionRecord, FileLockLease, HandoffPacket, LeaseMode,
    LeasePath, RepoPath, Sha256, Sibling, TaskContract,
};
use spawn_core::id::CommitId;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Task's latest contract revision and prior session bundle digest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldContract {
    /// Contract revision.
    pub revision: u32,
    /// Recorded canonical digest.
    pub digest: Sha256,
    /// Contract payload.
    pub contract: TaskContract,
    /// Prior bundle digest held by the session, if any.
    #[serde(default)]
    pub prior_bundle: Option<Sha256>,
}

impl HeldContract {
    /// Verify that this contract binds `task`/`revision` and matches `digest`.
    pub fn check(&self, task: i64) -> Result<(), String> {
        if self.contract.task != task || self.contract.revision != self.revision {
            return Err(format!(
                "the contract held for task {task} binds task {} revision {}",
                self.contract.task, self.contract.revision
            ));
        }
        let actual = self.contract.digest().map_err(|error| error.to_string())?;
        if actual != self.digest {
            return Err(format!(
                "task {task}'s contract revision {} rebuilds as {actual}, not the recorded {}",
                self.revision, self.digest
            ));
        }
        Ok(())
    }
}

/// Agent's sealed handoffs (newest first) and their latest control sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHandoffs {
    /// `session_seq` of the newest sealed handoff, or 0 when none.
    pub latest_seq: i64,
    /// Verified `(digest, packet)` pairs, newest first.
    pub records: Vec<(Sha256, HandoffPacket)>,
}

/// Coordination record fetched from PostgreSQL by digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextRecord {
    /// Task contract (`task.contracted`).
    Contract(Box<TaskContract>),
    /// Decision (`decision.recorded`).
    Decision(DecisionRecord),
    /// Sealed handoff (`task.reported`).
    Handoff(HandoffPacket),
}

impl ContextRecord {
    /// Encode as canonical `spawn-context-v1` bytes.
    pub fn encode(&self) -> Result<Vec<u8>, CoordError> {
        match self {
            Self::Contract(contract) => contract.encode(),
            Self::Decision(decision) => decision.encode(),
            Self::Handoff(handoff) => handoff.encode(),
        }
    }

    /// Control record type name.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Contract(_) => "task.contracted",
            Self::Decision(_) => "decision.recorded",
            Self::Handoff(_) => "task.reported",
        }
    }
}

macro_rules! ctrl_where {
    ($ty:literal) => {
        concat!(
            "e.session_id = 'session_control' and e.event_name = 'control.recorded' \
             and e.kind -> 'detail' -> 'record' ->> 'type' = '",
            $ty,
            "'"
        )
    };
}

macro_rules! in_force {
    () => {
        "d.superseded_by is null and (d.about = 'fleet' \
         or (d.about = 'mission' and d.about_id = $1) or (d.about = 'task' and d.about_id = $2))"
    };
}

macro_rules! siblings_of {
    () => {
        " from coord_leases l join mission_tasks k on k.id = l.task \
         where k.mission_id = $1 and l.task <> $2"
    };
}

macro_rules! latest_handoffs {
    () => {
        concat!(
            "with latest as ( \
               select h.task, h.event, h.digest, h.handoff, spawn_coord_task_open(h.task) as open \
                 from (select distinct on (k.id) k.id as task, e.id as event, \
                              e.kind -> 'detail' -> 'record' ->> 'handoff_digest' as digest, \
                              e.kind -> 'detail' -> 'record' -> 'handoff' as handoff \
                         from mission_tasks k join spawn_events e on ",
            ctrl_where!("task.reported"),
            " and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text \
              and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object' \
                        where k.mission_id = $1 order by k.id, e.session_seq desc) h)"
        )
    };
}

const HELD_CONTRACT: &str = r"
select jsonb_build_object(
         'revision', c.revision, 'digest', c.digest, 'contract', c.contract,
         'prior_bundle',
         (select p.contract -> 'context' ->> 'bundle'
            from coord_contracts p join mission_tasks pk on pk.id = p.task
           where pk.session_id = k.session_id
             and (p.task < c.task or (p.task = c.task and p.revision < c.revision))
           order by p.task desc, p.revision desc limit 1))
  from coord_contracts c join mission_tasks k on k.id = c.task
 where c.task = $1 order by c.revision desc limit 1";

const CONTRACT_OR_DECISION: &str = "select 'contract', c.contract from coord_contracts c where c.digest = $1 \
    union all select 'decision', d.decision from coord_decisions d where d.digest = $1 limit 1";

const DECISIONS_BY_DIGEST: &str =
    "select d.digest, d.decision from coord_decisions d where d.digest = any($1)";

const MISSION_SIBLINGS: &str = concat!(
    "select l.task, l.kind, l.path, l.mode",
    siblings_of!(),
    " order by l.task, l.kind = 'dir', l.path collate \"C\""
);

const HANDOFF: &str = concat!(
    "select e.kind -> 'detail' -> 'record' -> 'handoff' from spawn_events e where ",
    ctrl_where!("task.reported"),
    " and e.kind -> 'detail' -> 'record' ->> 'handoff_digest' = $1 order by e.session_seq limit 1"
);

const AGENT_HANDOFFS: &str = concat!(
    "select e.kind -> 'detail' -> 'record' ->> 'handoff_digest', \
            e.kind -> 'detail' -> 'record' -> 'handoff', e.session_seq \
       from mission_tasks k join spawn_events e on ",
    ctrl_where!("task.reported"),
    " and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text \
      and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object' \
      where k.agent_id = $1 order by e.session_seq desc limit $2"
);

const MISSION_SOURCE: &str = "select m.sources ->> 0 from mission_missions m where m.id = $1";

const BUNDLE_HEAD: &str = concat!(
    latest_handoffs!(),
    " select m.text, \
             greatest(coalesce((select max(c.event) from coord_contracts c), 0), \
                      coalesce((select max(d.event) from coord_decisions d), 0), \
                      coalesce((select max(h.event) from latest h), 0)), \
             (select count(*) from coord_decisions d where ",
    in_force!(),
    "), (select count(*)",
    siblings_of!(),
    "), (select count(distinct f.fact) from latest h \
         cross join lateral jsonb_array_elements(h.handoff -> 'facts') as f(fact)) \
       from mission_missions m where m.id = $1"
);

const DECISION_PAGE: &str = concat!(
    "select d.digest from coord_decisions d where ",
    in_force!(),
    " order by d.digest collate \"C\" offset $3 limit $4"
);

const SIBLING_PAGE: &str = concat!(
    "select l.task, l.kind, l.path, l.mode",
    siblings_of!(),
    " order by l.task, l.kind = 'dir', l.path collate \"C\" offset $3 limit $4"
);

const HANDOFF_PAGE: &str = concat!(
    latest_handoffs!(),
    ", best as ( \
       select distinct on (f.fact) h.task \
         from latest h cross join lateral jsonb_array_elements(h.handoff -> 'facts') as f(fact) \
        order by f.fact, h.open desc, h.event desc) \
     select h.digest, h.handoff from latest h where h.task in (select b.task from best b) \
      order by h.open desc, h.event desc offset $2 limit $3"
);

const TASK_MERGE: &str = r"
with task as (select k.session_id from mission_tasks k where k.id = $1),
since as (select min(c.event) as event from coord_contracts c where c.task = $1 and c.revision >
  coalesce((select max(o.revision) from coord_contracts o where o.task = $1
              and o.contract -> 'base' ->> 'commit' is distinct from (select l.contract -> 'base'
                ->> 'commit' from coord_contracts l where l.task = $1 order by l.revision desc limit 1)), 0)),
head as (
  select max(e.id) as id from spawn_events e, task
   where e.session_id = task.session_id and e.event_name = 'artifact.committed'
     and e.kind -> 'detail' -> 'artifact' ->> 'commit' = $2)
select head.id is not null,
       (select coalesce(spawn_commit_now(m.commit), m.commit)
          from (select e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
                  from spawn_events e, task
                 where e.session_id = task.session_id and e.event_name = 'artifact.committed'
                   and e.kind -> 'detail' ->> 'reason' = 'base_merged'
                   and e.id > coalesce(since.event, 0) and e.id <= head.id
                 order by e.id desc limit 1) m)
  from head, since";

const TASK_CHAIN_HANDOFF: &str = concat!(
    "select e.session_seq, e.kind -> 'detail' -> 'record' ->> 'handoff_digest', \
            e.kind -> 'detail' -> 'record' -> 'handoff' \
       from spawn_events e where ",
    ctrl_where!("task.reported"),
    " and e.kind -> 'detail' -> 'record' ->> 'id' = $1 \
      and e.kind -> 'detail' -> 'record' -> 'handoff' ->> 'contract' = $2 \
      and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object' \
      order by e.session_seq desc limit 1"
);

const TASK_CHAIN_GATED: &str = concat!(
    "select e.kind -> 'detail' -> 'record' from spawn_events e where ",
    ctrl_where!("task.gated"),
    " and e.session_seq > $2 and e.kind -> 'detail' -> 'record' ->> 'id' = $1 \
      and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'accepted' \
      and e.kind -> 'detail' -> 'record' ->> 'handoff_digest' = $3 \
      order by e.session_seq desc limit 1"
);

const TASK_CHAIN_REVIEWED: &str = concat!(
    "select e.kind -> 'detail' -> 'record' from spawn_events e where ",
    ctrl_where!("task.reviewed"),
    " and e.session_seq > $2 and e.kind -> 'detail' -> 'record' ->> 'id' = $1 \
      and e.kind -> 'detail' -> 'record' ->> 'accepted' = 'true' \
      and e.kind -> 'detail' -> 'record' ->> 'handoff_digest' = $3 \
      order by e.session_seq desc limit 1"
);

const SNAPSHOT_BY_ID: &str = "select id, git_oid, tree, parents from spawn_snapshots where id = $1";
const SNAPSHOT_BY_OID: &str =
    "select id, git_oid, tree, parents from spawn_snapshots where git_oid = $1";

/// Where a task's checkpoint stands against main ([`PostgresStore::task_merge`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskMerge {
    /// Checkpoint does not belong to the task's session.
    UnknownCheckpoint,
    /// No `base_merged` commit since the contract's base was set.
    Unmerged,
    /// Latest `base_merged` merge commit OID.
    Merged(String),
}

/// Signed post-report acceptance evidence for a task's latest sealed handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAcceptanceEvidence {
    /// No signed independent post-report acceptance recorded.
    Unverified,
    /// Accepted by a signed gate (`task.gated`).
    Gate {
        /// Verifier identity.
        verifier: String,
        /// Gate harness digest.
        verifier_digest: Sha256,
        /// Canonical digest of `task.gated`.
        evidence_digest: Sha256,
        /// Base64url Ed25519 signature.
        signature: String,
    },
    /// Accepted by a signed reviewer (`task.reviewed`).
    Review {
        /// Reviewer identity.
        reviewer: String,
        /// Canonical digest of `task.reviewed`.
        evidence_digest: Sha256,
        /// Base64url Ed25519 signature.
        signature: String,
    },
    /// Accepted by both a signed gate and a signed reviewer.
    GateAndReview {
        /// Verifier identity.
        verifier: String,
        /// Gate harness digest.
        verifier_digest: Sha256,
        /// Canonical digest of `task.gated`.
        gate_evidence_digest: Sha256,
        /// Base64url Ed25519 gate signature.
        gate_signature: String,
        /// Reviewer identity.
        reviewer: String,
        /// Canonical digest of `task.reviewed`.
        review_evidence_digest: Sha256,
        /// Base64url Ed25519 review signature.
        review_signature: String,
    },
}

/// Complete persisted coordination evidence for one task assembled in one `REPEATABLE READ` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskChainEvidence {
    /// Held contract revision and verified canonical digest.
    pub held: HeldContract,
    /// D6 root tree digest for `held.contract.base.snapshot`.
    pub base_tree: String,
    /// Judged baseline commit.
    pub judged_base: BaseRef,
    /// D6 root tree digest for `judged_base`.
    pub judged_base_tree: String,
    /// Producer agent identity.
    pub producer: String,
    /// Producer model label from task/preset/runtime metadata, when known.
    pub producer_model: Option<String>,
    /// Verified handoff digest.
    pub handoff_digest: Sha256,
    /// Latest sealed handoff packet.
    pub handoff: HandoffPacket,
    /// D6 snapshot digest for `handoff.commit`.
    pub handoff_snapshot: Sha256,
    /// Effective result commit OID.
    pub result_commit: CommitId,
    /// D6 snapshot digest for `result_commit`.
    pub result_snapshot: Sha256,
    /// D6 root tree digest for `result_commit`.
    pub result_tree: String,
    /// Parent D6 snapshot digests for `result_commit`.
    pub result_parents: Vec<Sha256>,
    /// Post-report acceptance evidence.
    pub acceptance: TaskAcceptanceEvidence,
    /// Gate host from `task.gated.env.host` when recorded.
    pub gate_host: Option<String>,
    /// Gate script SHA-256 from `task.gated.env.gate_script_sha256` when recorded.
    pub gate_script_sha256: Option<String>,
}

/// Persisted contract, handoff, and D6 metadata needed to sign a gate or review attestation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSigningContext {
    /// Current revision counter on `mission_tasks.revisions`.
    pub revisions: i32,
    /// Held contract revision and verified digest.
    pub held: HeldContract,
    /// D6 root tree digest for `held.contract.base.snapshot`.
    pub base_tree: String,
    /// Producer agent identity.
    pub producer: String,
    /// Producer model label from task/preset/runtime metadata, when known.
    pub producer_model: Option<String>,
    /// Effective handoff baseline.
    pub handoff_base: BaseRef,
    /// D6 root tree digest for `handoff_base`.
    pub handoff_base_tree: String,
    /// Canonical digest of `handoff`.
    pub handoff_digest: Sha256,
    /// Latest sealed handoff packet.
    pub handoff: HandoffPacket,
    /// D6 snapshot digest matching `handoff.commit`.
    pub handoff_snapshot: Sha256,
    /// D6 root tree digest matching `handoff.commit`.
    pub handoff_tree: String,
    /// Whether the mission enforces a gate.
    pub has_mission_gate: bool,
}

/// Canonical digest of a masked control evidence record with `"attestation_signature"` stripped.
pub fn evidence_record_digest(what: &str, record: &Value) -> Result<Sha256, StoreError> {
    let mut normalized = crate::control_mask::masked(record);
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("attestation_signature");
    }
    let bytes = serde_json::to_vec(&normalized)
        .map_err(|error| StoreError::Backend(format!("encode {what}: {error}")))?;
    Ok(Sha256::of(&bytes))
}

fn parse<R: serde::de::DeserializeOwned>(what: &str, body: Value) -> Result<R, StoreError> {
    serde_json::from_value(body).map_err(|error| {
        StoreError::Backend(format!("the recorded {what} does not parse: {error}"))
    })
}

fn parse_held_contract(task: i64, value: Value) -> Result<HeldContract, StoreError> {
    let held: HeldContract = serde_json::from_value(value)
        .map_err(|error| StoreError::Backend(format!("task {task}'s contract: {error}")))?;
    held.check(task).map_err(StoreError::Backend)?;
    Ok(held)
}

fn verify_handoff(
    recorded: Option<String>,
    body: Value,
    label: &str,
) -> Result<(Sha256, HandoffPacket), StoreError> {
    let packet: HandoffPacket = parse("handoff", body)?;
    let rebuilt = packet
        .digest()
        .map_err(|error| StoreError::Backend(format!("{label}: {error}")))?;
    if recorded.as_deref() != Some(rebuilt.to_string().as_str()) {
        return Err(StoreError::Backend(format!(
            "task {}'s handoff recorded as {} rebuilds as {rebuilt}",
            packet.task,
            recorded.unwrap_or_default()
        )));
    }
    Ok((rebuilt, packet))
}

fn read_held_contract_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
) -> Result<Option<HeldContract>, StoreError> {
    tx.query_opt(HELD_CONTRACT, &[&task])
        .map_err(|error| crate::backend(&error))?
        .map(|row| parse_held_contract(task, row.get(0)))
        .transpose()
}

impl PostgresStore {
    /// Latest verified contract revision for `task`, or `None`.
    pub fn task_contract_held(&self, task: i64) -> Result<Option<HeldContract>, StoreError> {
        self.query_opt_json(HELD_CONTRACT, &[&task])?
            .map(|v| parse_held_contract(task, v))
            .transpose()
    }

    /// Fetch and digest-verify a contract, decision, or handoff by `digest`.
    pub fn context_record(&self, digest: &Sha256) -> Result<Option<ContextRecord>, StoreError> {
        let text = digest.to_string();
        let record = match self.query_opt(CONTRACT_OR_DECISION, &[&text])? {
            Some(row) => {
                let kind: String = row.get(0);
                let body: Value = row.get(1);
                if kind == "contract" {
                    ContextRecord::Contract(Box::new(parse(&kind, body)?))
                } else {
                    ContextRecord::Decision(parse(&kind, body)?)
                }
            }
            None => match self.query_opt_json(HANDOFF, &[&text])? {
                Some(body) => ContextRecord::Handoff(parse("handoff", body)?),
                None => return Ok(None),
            },
        };
        let bytes = record
            .encode()
            .map_err(|error| StoreError::Backend(format!("{}: {error}", record.kind())))?;
        if Sha256::of(&bytes) != *digest {
            return Err(StoreError::Backend(format!(
                "the {} recorded as {digest} rebuilds as {}",
                record.kind(),
                Sha256::of(&bytes)
            )));
        }
        Ok(Some(record))
    }

    /// Batch-fetch and digest-verify decisions by `digests` in a single query.
    pub fn decision_records(
        &self,
        digests: &BTreeSet<Sha256>,
    ) -> Result<BTreeMap<Sha256, DecisionRecord>, StoreError> {
        if digests.is_empty() {
            return Ok(BTreeMap::new());
        }
        let keys: Vec<String> = digests.iter().map(ToString::to_string).collect();
        let rows = self.query(DECISIONS_BY_DIGEST, &[&keys])?;
        let mut decisions = BTreeMap::new();
        for row in rows {
            let text: String = row.get(0);
            let digest: Sha256 = text
                .parse()
                .map_err(|error| StoreError::Backend(format!("a decision digest: {error}")))?;
            let decision: DecisionRecord = parse("decision", row.get(1))?;
            let bytes = decision
                .encode()
                .map_err(|error| StoreError::Backend(format!("decision.recorded: {error}")))?;
            if Sha256::of(&bytes) != digest {
                return Err(StoreError::Backend(format!(
                    "the decision.recorded recorded as {digest} rebuilds as {}",
                    Sha256::of(&bytes)
                )));
            }
            decisions.insert(digest, decision);
        }
        Ok(decisions)
    }

    /// All active sibling leases held by open tasks in `mission`.
    pub fn mission_sibling_leases(&self, mission: i64) -> Result<BTreeSet<Sibling>, StoreError> {
        self.query(MISSION_SIBLINGS, &[&mission, &0i64])?
            .iter()
            .map(sibling_from_row)
            .collect()
    }

    /// Latest `limit` verified sealed handoffs for `agent` and their newest control sequence.
    pub fn agent_sealed_handoffs(
        &self,
        agent: &str,
        limit: usize,
    ) -> Result<AgentHandoffs, StoreError> {
        let limit = i64::try_from(limit)
            .map_err(|error| StoreError::Backend(format!("a handoff limit: {error}")))?;
        let rows = self.query(AGENT_HANDOFFS, &[&agent, &limit])?;
        let latest_seq = rows.first().map_or(0, |row| row.get(2));
        let records = rows
            .iter()
            .map(|row| verify_handoff(row.get(0), row.get(1), "a recorded handoff"))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(AgentHandoffs {
            latest_seq,
            records,
        })
    }

    /// Mission `mission`'s first source, or error when missing.
    pub fn mission_source(&self, mission: i64) -> Result<Option<String>, StoreError> {
        self.query_opt(MISSION_SOURCE, &[&mission])?
            .map(|row| row.get(0))
            .ok_or_else(|| StoreError::Rejected(format!("no mission {mission}")))
    }

    /// Fold a context bundle for `(mission, task)` inside one `REPEATABLE READ` snapshot.
    ///
    /// The closure returns structured [`StoreError`]s so a deadlock or
    /// serialization failure keeps its `BackendRetry` SQLSTATE and the
    /// snapshot transaction is retried instead of flattened to text.
    pub fn fold_bundle<T>(
        &self,
        mission: i64,
        task: i64,
        fold: impl FnOnce(&mut BundleSource<'_, '_>) -> Result<T, StoreError> + Clone,
    ) -> Result<T, String> {
        self.in_ro_tx(|tx| {
            let head = tx
                .query_opt(BUNDLE_HEAD, &[&mission, &task])
                .map_err(|error| crate::backend(&error))?
                .ok_or_else(|| StoreError::Rejected(format!("no mission {mission}")))?;
            let count = |col: usize| {
                usize::try_from(head.get::<_, i64>(col)).map_err(|error| {
                    StoreError::Rejected(format!("mission {mission}'s bundle counts: {error}"))
                })
            };
            let mut source = BundleSource {
                mission_text: head.get(0),
                through_event: head.get(1),
                totals: BundleTotals {
                    decisions: count(2)?,
                    siblings: count(3)?,
                    facts: count(4)?,
                },
                transaction: tx,
                mission,
                task,
            };
            let attempt = fold.clone();
            attempt(&mut source)
        })
        .map_err(|error| match error {
            StoreError::Rejected(message) => message,
            other => other.to_string(),
        })
    }

    /// Mission id for `task`, or `None`.
    pub fn task_mission(&self, task: i64) -> Result<Option<i64>, StoreError> {
        self.query_opt_scalar(
            "select mission_id from mission_tasks where id = $1",
            &[&task],
        )
    }

    /// Status of `checkpoint` for `task` relative to `base_merged` commits.
    pub fn task_merge(&self, task: i64, checkpoint: &str) -> Result<TaskMerge, StoreError> {
        let row = self.query_one(TASK_MERGE, &[&task, &checkpoint])?;
        Ok(
            match (row.get::<_, bool>(0), row.get::<_, Option<String>>(1)) {
                (false, _) => TaskMerge::UnknownCheckpoint,
                (true, None) => TaskMerge::Unmerged,
                (true, Some(merge)) => TaskMerge::Merged(merge),
            },
        )
    }

    /// Whether `task` has a signed post-report acceptance review bound to `handoff_digest` by another reviewer.
    pub fn has_signed_review_for_handoff(
        &self,
        task: i64,
        handoff_digest: &Sha256,
        producer: &str,
    ) -> Result<bool, StoreError> {
        self.in_ro_tx(|tx| {
            let Some(base) = read_task_base_tx(tx, task)? else {
                return Ok(false);
            };
            if base.handoff_digest != *handoff_digest {
                return Ok(false);
            }
            let (task_text, handoff_text) = (task.to_string(), handoff_digest.to_string());
            let Some(row) = tx
                .query_opt(
                    TASK_CHAIN_REVIEWED,
                    &[&task_text, &base.reported_seq, &handoff_text],
                )
                .map_err(|error| crate::backend(&error))?
            else {
                return Ok(false);
            };
            let record: Value = row.get(0);
            let Some(reviewer) = trimmed_field(&record, "by") else {
                return Ok(false);
            };
            Ok(trimmed_field(&record, "attestation_signature").is_some()
                && !reviewer.trim().eq_ignore_ascii_case(producer.trim()))
        })
    }

    /// Assemble [`TaskChainEvidence`] for all `tasks` in one `REPEATABLE READ` snapshot.
    pub fn task_chain_evidences(
        &self,
        tasks: &[i64],
    ) -> Result<Vec<Option<TaskChainEvidence>>, StoreError> {
        self.in_ro_tx(|tx| {
            tasks
                .iter()
                .map(|&task| read_task_evidence_tx(tx, task))
                .collect()
        })
    }

    /// Read [`TaskSigningContext`] for `task` in one `REPEATABLE READ` snapshot.
    pub fn task_signing_context(
        &self,
        task: i64,
    ) -> Result<Option<TaskSigningContext>, StoreError> {
        self.in_ro_tx(|tx| {
            Ok(read_task_base_tx(tx, task)?.map(|base| TaskSigningContext {
                revisions: base.revisions,
                held: base.held,
                base_tree: base.base_tree,
                producer: base.producer,
                producer_model: base.producer_model,
                handoff_base: base.handoff_base,
                handoff_base_tree: base.handoff_base_tree,
                handoff_digest: base.handoff_digest,
                handoff: base.handoff,
                handoff_snapshot: base.handoff_snap.id,
                handoff_tree: base.handoff_snap.tree,
                has_mission_gate: base.has_mission_gate,
            }))
        })
    }

    /// Batch-read persisted `(chain_digest, bundle)` rows for `task_ids` in one query.
    pub fn get_chain_bundles(
        &self,
        task_ids: &[i64],
    ) -> Result<BTreeMap<i64, (String, Value)>, StoreError> {
        if task_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows = self.query(
            "select task, chain_digest, bundle from coord_chain_bundles where task = any($1)",
            &[&task_ids],
        )?;
        Ok(rows
            .into_iter()
            .map(|row| (row.get::<_, i64>(0), (row.get(1), row.get(2))))
            .collect())
    }

    /// Batch-read persisted `(chain_digest, bundle_sha256)` fingerprints for `task_ids`.
    pub fn get_chain_bundle_fingerprints(
        &self,
        task_ids: &[i64],
    ) -> Result<BTreeMap<i64, (String, String)>, StoreError> {
        if task_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows = self.query(
            "select task, chain_digest, \
                    coalesce(bundle_sha256, encode(sha256(convert_to(bundle::text, 'UTF8')), 'hex')) \
               from coord_chain_bundles where task = any($1)",
            &[&task_ids],
        )?;
        Ok(rows
            .into_iter()
            .map(|row| (row.get::<_, i64>(0), (row.get(1), row.get(2))))
            .collect())
    }
}

struct SnapshotMeta {
    id: Sha256,
    git_oid: String,
    tree: String,
    parents: Vec<Sha256>,
}

struct TaskBaseTx {
    revisions: i32,
    held: HeldContract,
    base_tree: String,
    handoff_base: BaseRef,
    handoff_base_tree: String,
    producer: String,
    producer_model: Option<String>,
    reported_seq: i64,
    handoff_digest: Sha256,
    handoff: HandoffPacket,
    handoff_snap: SnapshotMeta,
    has_mission_gate: bool,
}

fn require_snapshot_tx(
    tx: &mut postgres::Transaction<'_>,
    sql: &str,
    param: &str,
    label: &str,
    missing_desc: &str,
) -> Result<SnapshotMeta, StoreError> {
    let row = tx
        .query_opt(sql, &[&param])
        .map_err(|error| crate::backend(&error))?
        .ok_or_else(|| StoreError::Backend(format!("{missing_desc} has no D6 snapshot")))?;
    let (id_raw, git_oid, tree, parents_raw): (String, String, String, Vec<String>) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    let id: Sha256 = id_raw
        .parse()
        .map_err(|error| StoreError::Backend(format!("{label} snapshot {id_raw}: {error}")))?;
    let parents = parents_raw
        .into_iter()
        .map(|raw| {
            raw.parse()
                .map_err(|error| StoreError::Backend(format!("{label} parent {raw}: {error}")))
        })
        .collect::<Result<Vec<Sha256>, _>>()?;
    Ok(SnapshotMeta {
        id,
        git_oid,
        tree,
        parents,
    })
}

fn resolve_handoff_base_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
    held: &HeldContract,
    base_snap: &SnapshotMeta,
    handoff_commit: &CommitId,
) -> Result<(BaseRef, String), StoreError> {
    let row = tx
        .query_one(TASK_MERGE, &[&task, &handoff_commit.as_str()])
        .map_err(|error| crate::backend(&error))?;
    let Some(merge_oid) = row
        .get::<_, bool>(0)
        .then_some(row.get::<_, Option<String>>(1))
        .flatten()
    else {
        return Ok((held.contract.base.clone(), base_snap.tree.clone()));
    };
    let merge_snap = require_snapshot_tx(
        tx,
        SNAPSHOT_BY_OID,
        &merge_oid,
        "base_merge",
        &format!("task {task}'s base_merged commit {merge_oid}"),
    )?;
    let main_parent_str = merge_snap
        .parents
        .get(1)
        .ok_or_else(|| {
            StoreError::Backend(format!(
                "task {task}'s base_merged snapshot {} lacks main parent",
                merge_snap.id
            ))
        })?
        .to_string();
    let main_snap = require_snapshot_tx(
        tx,
        SNAPSHOT_BY_ID,
        &main_parent_str,
        "base_merged_main",
        &format!("task {task}'s base_merged main snapshot {main_parent_str}"),
    )?;
    let commit = CommitId::new(&main_snap.git_oid).map_err(|error| {
        StoreError::Backend(format!(
            "task {task}'s base_merged main commit {:?}: {error}",
            main_snap.git_oid
        ))
    })?;
    Ok((
        BaseRef {
            commit,
            snapshot: main_snap.id,
        },
        main_snap.tree,
    ))
}

fn read_task_base_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
) -> Result<Option<TaskBaseTx>, StoreError> {
    let Some(held) = read_held_contract_tx(tx, task)? else {
        return Ok(None);
    };
    let task_row = tx
        .query_opt(
            "select k.agent_id, k.revisions, (m.gate is not null), \
                    coalesce(nullif(btrim(k.model_label), ''), nullif(btrim(gp.model_label), ''), \
                             (select nullif(btrim(e.kind -> 'detail' -> 'launch' ->> 'model'), '') \
                                from spawn_events e \
                               where e.session_id = k.session_id and e.event_name = 'execution.started' \
                               order by e.session_seq desc limit 1)) \
               from mission_tasks k \
               join mission_missions m on m.id = k.mission_id \
               left join grading_presets gp on gp.preset_id = k.preset_id \
              where k.id = $1",
            &[&task],
        )
        .map_err(|error| crate::backend(&error))?
        .ok_or_else(|| StoreError::Backend(format!("task {task} has no row in mission_tasks")))?;
    let (producer, revisions, has_mission_gate, producer_model): (
        String,
        i32,
        bool,
        Option<String>,
    ) = (
        task_row.get(0),
        task_row.get(1),
        task_row.get(2),
        task_row.get(3),
    );
    let (task_text, held_digest_text) = (task.to_string(), held.digest.to_string());
    let Some(reported_row) = tx
        .query_opt(TASK_CHAIN_HANDOFF, &[&task_text, &held_digest_text])
        .map_err(|error| crate::backend(&error))?
    else {
        return Ok(None);
    };
    let reported_seq: i64 = reported_row.get(0);
    let (handoff_digest, handoff) = verify_handoff(
        reported_row.get(1),
        reported_row.get(2),
        &format!("task {task}'s handoff"),
    )?;
    let base_snap_str = held.contract.base.snapshot.to_string();
    let base_snap = require_snapshot_tx(
        tx,
        SNAPSHOT_BY_ID,
        &base_snap_str,
        "base",
        &format!("task {task}'s base snapshot {base_snap_str}"),
    )?;
    let (handoff_base, handoff_base_tree) =
        resolve_handoff_base_tx(tx, task, &held, &base_snap, &handoff.commit)?;
    let handoff_snap = require_snapshot_tx(
        tx,
        SNAPSHOT_BY_OID,
        handoff.commit.as_str(),
        "handoff",
        &format!("task {task}'s handoff commit {}", handoff.commit.as_str()),
    )?;
    Ok(Some(TaskBaseTx {
        revisions,
        held,
        base_tree: base_snap.tree,
        handoff_base,
        handoff_base_tree,
        producer,
        producer_model,
        reported_seq,
        handoff_digest,
        handoff,
        handoff_snap,
        has_mission_gate,
    }))
}

fn trimmed_field(record: &Value, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(ToOwned::to_owned)
}

struct GateAcceptanceResolved {
    judged_base: BaseRef,
    judged_base_tree: String,
    result_commit: CommitId,
    result_snap: SnapshotMeta,
    acceptance: TaskAcceptanceEvidence,
    gate_host: Option<String>,
    gate_script_sha256: Option<String>,
}

fn resolve_gate_acceptance_tx(
    tx: &mut postgres::Transaction<'_>,
    base: &TaskBaseTx,
    record: &Value,
) -> Result<Option<GateAcceptanceResolved>, StoreError> {
    let (Some(candidate_str), Some(hc), Some(verifier), Some(vd_str), Some(signature)) = (
        trimmed_field(record, "candidate"),
        trimmed_field(record, "handoff_commit"),
        trimmed_field(record, "verifier"),
        trimmed_field(record, "verifier_digest"),
        trimmed_field(record, "attestation_signature"),
    ) else {
        return Ok(None);
    };
    let (Ok(candidate_commit), Ok(verifier_digest)) =
        (CommitId::new(&candidate_str), vd_str.parse::<Sha256>())
    else {
        return Ok(None);
    };
    if hc != base.handoff.commit.as_str() {
        return Ok(None);
    }
    let task_id = base.held.contract.task;
    let base_str = trimmed_field(record, "base")
        .ok_or_else(|| StoreError::Backend(format!("task {task_id}'s gated record lacks base")))?;
    let judged_base_commit = CommitId::new(&base_str)
        .map_err(|error| StoreError::Backend(format!("task {task_id}'s gated base: {error}")))?;
    let judged_base_snap = require_snapshot_tx(
        tx,
        SNAPSHOT_BY_OID,
        judged_base_commit.as_str(),
        "judged_base",
        &format!(
            "task {task_id}'s gated base {}",
            judged_base_commit.as_str()
        ),
    )?;
    let result_snap = require_snapshot_tx(
        tx,
        SNAPSHOT_BY_OID,
        candidate_commit.as_str(),
        "result",
        &format!(
            "task {task_id}'s gated candidate {}",
            candidate_commit.as_str()
        ),
    )?;
    let evidence_digest = evidence_record_digest("task.gated", record)?;
    let env = record.get("env");
    let gate_host = env.and_then(|e| trimmed_field(e, "host"));
    let gate_script_sha256 = env.and_then(|e| trimmed_field(e, "gate_script_sha256"));
    Ok(Some(GateAcceptanceResolved {
        judged_base: BaseRef {
            commit: judged_base_commit,
            snapshot: judged_base_snap.id,
        },
        judged_base_tree: judged_base_snap.tree,
        result_commit: candidate_commit,
        result_snap,
        acceptance: TaskAcceptanceEvidence::Gate {
            verifier,
            verifier_digest,
            evidence_digest,
            signature,
        },
        gate_host,
        gate_script_sha256,
    }))
}

fn resolve_review_acceptance(record: &Value) -> Result<TaskAcceptanceEvidence, StoreError> {
    let (Some(reviewer), Some(signature)) = (
        trimmed_field(record, "by"),
        trimmed_field(record, "attestation_signature"),
    ) else {
        return Ok(TaskAcceptanceEvidence::Unverified);
    };
    Ok(TaskAcceptanceEvidence::Review {
        reviewer,
        evidence_digest: evidence_record_digest("task.reviewed", record)?,
        signature,
    })
}

fn read_task_evidence_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
) -> Result<Option<TaskChainEvidence>, StoreError> {
    let Some(base) = read_task_base_tx(tx, task)? else {
        return Ok(None);
    };
    let (task_text, handoff_digest_text) = (task.to_string(), base.handoff_digest.to_string());
    let params: &crate::Params<'_> = &[&task_text, &base.reported_seq, &handoff_digest_text];
    let gated = tx
        .query_opt(TASK_CHAIN_GATED, params)
        .map_err(|error| crate::backend(&error))?
        .map(|row| resolve_gate_acceptance_tx(tx, &base, &row.get::<_, Value>(0)))
        .transpose()?
        .flatten();
    let reviewed = tx
        .query_opt(TASK_CHAIN_REVIEWED, params)
        .map_err(|error| crate::backend(&error))?
        .map(|row| resolve_review_acceptance(&row.get::<_, Value>(0)))
        .transpose()?;
    let handoff_snapshot = base.handoff_snap.id;
    let (
        judged_base,
        judged_base_tree,
        result_commit,
        result_snap,
        acceptance,
        gate_host,
        gate_script_sha256,
    ) = match (gated, reviewed) {
        (Some(resolved), maybe_review) => {
            let acc = match (resolved.acceptance, maybe_review) {
                (
                    TaskAcceptanceEvidence::Gate {
                        verifier,
                        verifier_digest,
                        evidence_digest: gate_evidence_digest,
                        signature: gate_signature,
                    },
                    Some(TaskAcceptanceEvidence::Review {
                        reviewer,
                        evidence_digest: review_evidence_digest,
                        signature: review_signature,
                    }),
                ) => TaskAcceptanceEvidence::GateAndReview {
                    verifier,
                    verifier_digest,
                    gate_evidence_digest,
                    gate_signature,
                    reviewer,
                    review_evidence_digest,
                    review_signature,
                },
                (gate_acc, _) => gate_acc,
            };
            (
                resolved.judged_base,
                resolved.judged_base_tree,
                resolved.result_commit,
                resolved.result_snap,
                acc,
                resolved.gate_host,
                resolved.gate_script_sha256,
            )
        }
        (None, maybe_review) => (
            base.handoff_base,
            base.handoff_base_tree,
            base.handoff.commit.clone(),
            base.handoff_snap,
            maybe_review.unwrap_or(TaskAcceptanceEvidence::Unverified),
            None,
            None,
        ),
    };
    Ok(Some(TaskChainEvidence {
        held: base.held,
        base_tree: base.base_tree,
        judged_base,
        judged_base_tree,
        producer: base.producer,
        producer_model: base.producer_model,
        handoff_digest: base.handoff_digest,
        handoff: base.handoff,
        handoff_snapshot,
        result_commit,
        result_snapshot: result_snap.id,
        result_tree: result_snap.tree,
        result_parents: result_snap.parents,
        acceptance,
        gate_host,
        gate_script_sha256,
    }))
}

/// Read-only snapshot source for folding a mission context bundle ([`PostgresStore::fold_bundle`]).
pub struct BundleSource<'a, 'b> {
    transaction: &'a mut postgres::Transaction<'b>,
    mission: i64,
    task: i64,
    /// Mission goal text.
    pub mission_text: String,
    /// Latest event id covered by the snapshot.
    pub through_event: i64,
    /// Total counts across all pages.
    pub totals: BundleTotals,
}

/// Total counts of decisions, sibling leases, and facts available to a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleTotals {
    /// Decisions in force.
    pub decisions: usize,
    /// Other open tasks' leases.
    pub siblings: usize,
    /// Distinct facts across latest sealed handoffs.
    pub facts: usize,
}

impl BundleSource<'_, '_> {
    /// Page of decision digests in force.
    pub fn decisions(&mut self, offset: usize, limit: usize) -> Result<Vec<Sha256>, StoreError> {
        let (offset, limit) = bounds(offset, limit)?;
        self.transaction
            .query(DECISION_PAGE, &[&self.mission, &self.task, &offset, &limit])
            .map_err(|error| crate::backend(&error))?
            .iter()
            .map(|row| {
                row.get::<_, String>(0)
                    .parse()
                    .map_err(|error| StoreError::Backend(format!("a decision digest: {error}")))
            })
            .collect()
    }

    /// Page of other open tasks' leases.
    pub fn siblings(&mut self, offset: usize, limit: usize) -> Result<Vec<Sibling>, StoreError> {
        let (offset, limit) = bounds(offset, limit)?;
        self.transaction
            .query(SIBLING_PAGE, &[&self.mission, &self.task, &offset, &limit])
            .map_err(|error| crate::backend(&error))?
            .iter()
            .map(sibling_from_row)
            .collect()
    }

    /// Page of latest verified sealed handoffs carrying unique facts.
    pub fn handoffs(
        &mut self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<HandoffPacket>, StoreError> {
        let (offset, limit) = bounds(offset, limit)?;
        self.transaction
            .query(HANDOFF_PAGE, &[&self.mission, &offset, &limit])
            .map_err(|error| crate::backend(&error))?
            .iter()
            .map(|row| Ok(verify_handoff(row.get(0), row.get(1), "a recorded handoff")?.1))
            .collect()
    }
}

fn bounds(offset: usize, limit: usize) -> Result<(i64, i64), StoreError> {
    let sql = |n: usize| {
        i64::try_from(n).map_err(|error| StoreError::Backend(format!("a page bound: {error}")))
    };
    Ok((sql(offset)?, sql(limit)?))
}

fn sibling_from_row(row: &postgres::Row) -> Result<Sibling, StoreError> {
    let task = row.get(0);
    lease_of(row.get(1), row.get(2), row.get(3))
        .map(|lease| Sibling { task, lease })
        .map_err(|error| StoreError::Backend(format!("task {task}'s lease: {error}")))
}

fn lease_of(kind: &str, root: &str, mode: &str) -> Result<FileLockLease, String> {
    let root = RepoPath::new(root).map_err(|error| error.to_string())?;
    let path = match kind {
        "file" => LeasePath::File(root),
        "dir" => LeasePath::Dir(root),
        other => return Err(format!("a lease of kind {other:?}")),
    };
    let mode = match mode {
        "exclusive" => LeaseMode::Exclusive,
        "shared" => LeaseMode::Shared,
        other => return Err(format!("a lease held {other:?}")),
    };
    Ok(FileLockLease { path, mode })
}

pub(crate) fn sibling(value: &Value) -> Result<(i64, FileLockLease), String> {
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
    let task = value
        .get("task")
        .and_then(Value::as_i64)
        .ok_or("a sibling lease names no task")?;
    Ok((task, lease_of(field("kind"), field("path"), field("mode"))?))
}

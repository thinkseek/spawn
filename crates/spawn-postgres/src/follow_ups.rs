//! Persistence for the `spawn_follow_ups` ledger decoded into [`spawn_core::follow_up`].

use std::collections::BTreeMap;

use postgres::Row;
use spawn_core::follow_up::{
    FollowUpId, FollowUpKey, FollowUpNote, OpenFollowUp, Resolution, ValidatedRequest,
    decode_stored_note,
};
use spawn_core::id::{CommandId, SessionId};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;

use crate::PostgresStore;
use crate::row::{corrupt, session_id};

/// One `spawn_follow_ups` row decoded into the canonical ADT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUpRow {
    /// Store-assigned positive id.
    pub id: FollowUpId,
    /// Target session.
    pub session_id: SessionId,
    /// Caller-chosen idempotency key.
    pub key: FollowUpKey,
    /// Due instant in epoch ms.
    pub due_at: Timestamp,
    /// Validated credential-redacted note.
    pub note: FollowUpNote,
    /// Creator (`human` or `spawn_supervisor`).
    pub set_by: String,
    /// Creation timestamp in epoch ms.
    pub set_at: Timestamp,
    /// Open/told/cancelled resolution.
    pub resolution: Resolution,
}

const DELIVERED_DISPATCH_COMMANDS_SQL: &str = "select tag, min(c.id) as cmd_id \
   from spawn_commands c, \
        jsonb_array_elements_text( \
            case jsonb_typeof(c.action -> 'tags') \
                when 'array' then c.action -> 'tags' else '[]'::jsonb end) tag \
  where c.session_id = $1 and c.principal = 'spawn-dispatch' and c.succeeded and tag = any($2) \
  group by tag";

const LIST_ROWS_SQL: &str = "select id, session_id, key, due_ms, note, set_by, set_at_ms, \
       status, closed_at_ms, told_command_id \
  from spawn_follow_ups where $1::text is null or session_id = $1 order by id";

const OPEN_FOLLOW_UPS_SQL: &str = "select spawn_now_ms() as now_ms, \
       coalesce((select jsonb_agg(jsonb_build_object( \
           'id', id, 'session_id', session_id, 'key', key, 'due_ms', due_ms, 'note', note \
       ) order by due_ms, id) from spawn_follow_ups where status = 'open'), '[]'::jsonb) as rows";

#[derive(serde::Deserialize)]
struct OpenFollowUpPayload {
    id: i64,
    session_id: String,
    key: String,
    due_ms: i64,
    note: String,
}

fn pos_command_id(raw: i64, msg: &str) -> Result<CommandId, StoreError> {
    u64::try_from(raw)
        .ok()
        .filter(|&v| v > 0)
        .map(CommandId)
        .ok_or_else(|| corrupt(msg))
}

fn decode_resolution(row: &Row) -> Result<Resolution, StoreError> {
    let status: String = row.try_get("status").map_err(corrupt)?;
    let closed_at: Option<i64> = row.try_get("closed_at_ms").map_err(corrupt)?;
    let told_command: Option<i64> = row.try_get("told_command_id").map_err(corrupt)?;
    match status.as_str() {
        "open" => {
            if closed_at.is_some() || told_command.is_some() {
                return Err(corrupt(
                    "open follow-up row carries a terminal marker (closed_at_ms or told_command_id)",
                ));
            }
            Ok(Resolution::Open {})
        }
        "told" => {
            let at = closed_at.ok_or_else(|| corrupt("told follow-up row lacks closed_at_ms"))?;
            let command =
                told_command.ok_or_else(|| corrupt("told follow-up row lacks told_command_id"))?;
            let command_id = pos_command_id(
                command,
                "told follow-up row carries non-positive told_command_id",
            )?;
            Ok(Resolution::Told {
                at: Timestamp(at),
                command_id,
            })
        }
        "cancelled" => {
            let at =
                closed_at.ok_or_else(|| corrupt("cancelled follow-up row lacks closed_at_ms"))?;
            if told_command.is_some() {
                return Err(corrupt("cancelled follow-up row carries told_command_id"));
            }
            Ok(Resolution::Cancelled { at: Timestamp(at) })
        }
        other => Err(corrupt(format!("unknown follow-up status {other:?}"))),
    }
}

fn decode_follow_up_row(row: &Row) -> Result<FollowUpRow, StoreError> {
    Ok(FollowUpRow {
        id: FollowUpId::new(row.try_get::<_, i64>("id").map_err(corrupt)?).map_err(corrupt)?,
        session_id: session_id(row, "session_id")?,
        key: FollowUpKey::new(row.try_get::<_, String>("key").map_err(corrupt)?)
            .map_err(corrupt)?,
        note: decode_stored_note(&row.try_get::<_, String>("note").map_err(corrupt)?)
            .map_err(|e| corrupt(e.0))?,
        due_at: Timestamp(row.try_get::<_, i64>("due_ms").map_err(corrupt)?),
        set_at: Timestamp(row.try_get::<_, i64>("set_at_ms").map_err(corrupt)?),
        set_by: row.try_get("set_by").map_err(corrupt)?,
        resolution: decode_resolution(row)?,
    })
}

impl PostgresStore {
    /// Create a follow-up from a validated request (idempotent on identical fields).
    pub fn follow_up_set(
        &self,
        session: &SessionId,
        req: &ValidatedRequest,
    ) -> Result<FollowUpId, StoreError> {
        let (key, due_at, note) = (req.key().as_str(), req.due_at().0, req.note().as_str());
        let raw: i64 = self.query_scalar(
            "select spawn_follow_up_set($1, $2, $3, $4)",
            &[&session.as_str(), &key, &due_at, &note],
        )?;
        FollowUpId::new(raw).map_err(corrupt)
    }

    /// Cancel an open follow-up.
    pub fn follow_up_cancel(&self, id: FollowUpId) -> Result<(), StoreError> {
        self.query_one("select spawn_follow_up_cancel($1)", &[&id.as_i64()])?;
        Ok(())
    }

    /// Mark an open follow-up told, bound to the delivering command id.
    pub fn follow_up_told(&self, id: FollowUpId, command_id: CommandId) -> Result<(), StoreError> {
        let command = i64::try_from(command_id.0).map_err(|_| {
            StoreError::Rejected(format!(
                "follow-up command id {} does not fit a bigint column",
                command_id.0
            ))
        })?;
        self.query_one(
            "select spawn_follow_up_told($1, $2)",
            &[&id.as_i64(), &command],
        )?;
        Ok(())
    }

    /// Read the database clock and all open follow-ups ordered by `(due_at, id)`.
    pub fn open_follow_ups(&self) -> Result<(Timestamp, Vec<OpenFollowUp>), StoreError> {
        let row = self.query_one(OPEN_FOLLOW_UPS_SQL, &[])?;
        let now: i64 = row.try_get("now_ms").map_err(corrupt)?;
        let payloads: Vec<OpenFollowUpPayload> =
            serde_json::from_value(row.try_get("rows").map_err(corrupt)?).map_err(corrupt)?;
        let open = payloads
            .into_iter()
            .map(|p| {
                Ok(OpenFollowUp::new(
                    FollowUpId::new(p.id).map_err(corrupt)?,
                    SessionId::new(p.session_id).map_err(corrupt)?,
                    p.key,
                    Timestamp(p.due_ms),
                    decode_stored_note(&p.note).map_err(|e| corrupt(e.0))?,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok((Timestamp(now), open))
    }

    /// Read the database clock (`spawn_now_ms()`).
    pub fn follow_up_now_ms(&self) -> Result<Timestamp, StoreError> {
        Ok(Timestamp(self.query_scalar("select spawn_now_ms()", &[])?))
    }

    /// List all follow-up rows (optionally filtered by session) with the database clock.
    pub fn list_follow_ups(
        &self,
        session: Option<&SessionId>,
    ) -> Result<(Timestamp, Vec<FollowUpRow>), StoreError> {
        let session_key: Option<&str> = session.map(SessionId::as_str);
        let mut client = self.lock();
        let now: i64 = client
            .query_one("select spawn_now_ms()", &[])
            .map_err(|e| crate::backend(&e))?
            .get(0);
        let listed = client
            .query(LIST_ROWS_SQL, &[&session_key])
            .map_err(|e| crate::backend(&e))?
            .iter()
            .map(decode_follow_up_row)
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok((Timestamp(now), listed))
    }

    /// Earliest succeeded `spawn-dispatch` command id per delivered tag for `session_id`.
    pub fn delivered_dispatch_commands(
        &self,
        session_id: &str,
        tags: &[String],
    ) -> Result<BTreeMap<String, CommandId>, StoreError> {
        if tags.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.query(DELIVERED_DISPATCH_COMMANDS_SQL, &[&session_id, &tags])?
            .iter()
            .map(|row| {
                let tag: String = row.try_get("tag").map_err(corrupt)?;
                let cmd = pos_command_id(
                    row.try_get("cmd_id").map_err(corrupt)?,
                    "delivered dispatch command id is not a positive bigint",
                )?;
                Ok((tag, cmd))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn qa438_delivered_dispatch_commands_matrix_min_id_filters_and_malformed_tags() {
        let schema = crate::testing::TestSchema::new("qa438_delivered");
        let store = schema.store();
        let mut admin =
            postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin connection");
        admin
            .batch_execute(&format!(
                r#"set search_path to {schema};
                insert into spawn_commands (id, principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms) values
                    (5001, 'spawn-dispatch', 'qa438-matrix-5001', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":["session_qa_a follow-up-101"]}}'::jsonb, 'finished', true, 1700000000001),
                    (5002, 'spawn-dispatch', 'qa438-matrix-5002', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":["session_qa_a follow-up-101","session_qa_a follow-up-102"]}}'::jsonb, 'finished', true, 1700000000002),
                    (5003, 'spawn-dispatch', 'qa438-matrix-5003', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":["session_qa_a follow-up-101"]}}'::jsonb, 'failed', false, 1700000000003),
                    (5004, 'spawn-dispatch', 'qa438-matrix-5004', 'agent_supervisor', 'session_qa_other', '{{"type":"input","tags":["session_qa_a follow-up-101"]}}'::jsonb, 'finished', true, 1700000000004),
                    (5005, 'spawn-other', 'qa438-matrix-5005', 'agent_x', 'session_qa_a', '{{"type":"input","tags":["session_qa_a follow-up-101"]}}'::jsonb, 'finished', true, 1700000000005),
                    (5006, 'spawn-dispatch', 'qa438-matrix-5006', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":["session_qa_a follow-up-101"]}}'::jsonb, 'finished', null, 1700000000006),
                    (5007, 'spawn-dispatch', 'qa438-matrix-5007', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":"session_qa_a follow-up-101"}}'::jsonb, 'finished', true, 1700000000007),
                    (5008, 'spawn-dispatch', 'qa438-matrix-5008', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":{{"nested":true}}}}'::jsonb, 'finished', true, 1700000000008),
                    (5009, 'spawn-dispatch', 'qa438-matrix-5009', 'agent_supervisor', 'session_qa_a', '{{"type":"input"}}'::jsonb, 'finished', true, 1700000000009),
                    (5010, 'spawn-dispatch', 'qa438-matrix-5010', 'agent_supervisor', 'session_qa_a', '{{"type":"input","tags":["session_qa_a follow-up-103"]}}'::jsonb, 'finished', true, 1700000000010);
                select setval(pg_get_serial_sequence('spawn_commands', 'id'), (select max(id) from spawn_commands));"#
            ))
            .expect("seed qa438");

        let (t1, t2, t3) = (
            "session_qa_a follow-up-101".to_string(),
            "session_qa_a follow-up-102".to_string(),
            "session_qa_a follow-up-103".to_string(),
        );
        assert!(
            store
                .delivered_dispatch_commands("session_qa_a", &[])
                .unwrap()
                .is_empty()
        );
        let matrix = store
            .delivered_dispatch_commands("session_qa_a", &[t1.clone(), t2.clone(), t3.clone()])
            .unwrap();
        assert_eq!(
            (matrix.len(), matrix[&t1].0, matrix[&t2].0, matrix[&t3].0),
            (3, 5001, 5002, 5010)
        );
        let single = store
            .delivered_dispatch_commands("session_qa_a", std::slice::from_ref(&t1))
            .unwrap();
        assert_eq!((single.len(), single[&t1].0), (1, 5001));
        let other = store
            .delivered_dispatch_commands("session_qa_other", std::slice::from_ref(&t1))
            .unwrap();
        assert_eq!((other.len(), other[&t1].0), (1, 5004));
        assert!(
            store
                .delivered_dispatch_commands("session_qa_none", std::slice::from_ref(&t1))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            admin
                .query_one(
                    "select count(*) from spawn_commands where id between 5007 and 5009",
                    &[]
                )
                .unwrap()
                .get::<_, i64>(0),
            3
        );
    }

    #[test]
    fn open_follow_ups_single_rtt_empty_populated_order_and_supervisor_access() {
        use super::{CommandId, SessionId, Timestamp};
        use spawn_core::follow_up::{Request, When};

        let schema = crate::testing::TestSchema::new("open_follow_ups_rtt");
        let store = schema.store();
        let (empty_now, empty_rows) = store.open_follow_ups().unwrap();
        assert!(empty_now.0 > 0 && empty_rows.is_empty());

        let sa = SessionId::new("session_fu_rtt_a").unwrap();
        let sb = SessionId::new("session_fu_rtt_b").unwrap();
        let now = empty_now.0;
        let set = |session: &SessionId, key: &str, due_at: i64, note: &str| {
            let req = Request {
                when: When::At(Timestamp(due_at)),
                note: note.to_owned(),
                key: key.to_owned(),
            }
            .validate(Timestamp(now), 0)
            .unwrap();
            store.follow_up_set(session, &req).unwrap()
        };
        let id_late = set(&sa, "late", now + 300_000, "late note");
        let id_t1 = set(&sb, "tie-1", now + 120_000, "tie one");
        let id_cancel = set(&sa, "cancelled", now + 90_000, "cancel me");
        let id_told = set(&sb, "told", now + 100_000, "tell me");
        let id_t2 = set(&sa, "tie-2", now + 120_000, "tie two");
        store.follow_up_cancel(id_cancel).unwrap();
        store.follow_up_told(id_told, CommandId(77)).unwrap();

        let (pop_now, open) = store.open_follow_ups().unwrap();
        assert!(pop_now.0 >= empty_now.0);
        let summary: Vec<_> = open
            .iter()
            .map(|r| {
                (
                    r.id().as_i64(),
                    r.session_id().as_str(),
                    r.key(),
                    r.due_at().0,
                    r.note().as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    id_t1.as_i64(),
                    "session_fu_rtt_b",
                    "tie-1",
                    now + 120_000,
                    "tie one"
                ),
                (
                    id_t2.as_i64(),
                    "session_fu_rtt_a",
                    "tie-2",
                    now + 120_000,
                    "tie two"
                ),
                (
                    id_late.as_i64(),
                    "session_fu_rtt_a",
                    "late",
                    now + 300_000,
                    "late note"
                ),
            ]
        );
        let base_url = schema.url();
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{}", schema.name());
        let sup_url = crate::role_url_with_passfile(
            &schema_url,
            "spawn_supervisor",
            crate::testing::TestSchema::passfile().as_deref(),
        )
        .unwrap();
        let (sup_now, sup_open) = super::PostgresStore::connect_with_options(
            &sup_url,
            &crate::testing::test_connect_options(),
        )
        .unwrap()
        .open_follow_ups()
        .unwrap();
        assert!(sup_now.0 >= pop_now.0 && sup_open == open);
    }
}

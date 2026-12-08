//! Multi-agent coordination in the store ([`spawn_core::coord`]): a task's
//! contract and its leases (`spawn_task_contract`), a decision of the
//! supervisor or the owner (`spawn_decision_record`), and a report sealed
//! with its handoff (`spawn_task_reported`'s handoff).
//!
//! A contract or a decision goes to SQL as its canonical
//! `spawn-context-v1` text, so the digest SQL records is the sha256 of the
//! very bytes workers later fetch by digest; a handoff goes with the digest
//! of its canonical bytes. The SQL functions check the rest (who may write,
//! open tasks, revisions, lease collisions) under their locks.

use serde::Serialize;
use spawn_core::coord::{Canonical, DecisionRecord, HandoffPacket, TaskContract};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::missions::masked_strings;

impl PostgresStore {
    /// Record `contract` as its task's next revision (`task.contracted`) and
    /// return the record's event id; the same revision with the same bytes
    /// again returns the event already made. Refused when the caller may
    /// not write contracts, the task is closed or not of the contract's
    /// mission, or the revision is not the task's next; and with
    /// [`StoreError::Rejected`] (SQLSTATE `23P01`, naming the holding
    /// tasks) when a lease collides with one another open task holds on the
    /// contract's source.
    pub fn task_contract(&self, contract: &TaskContract) -> Result<i64, StoreError> {
        let text = canonical_text("contract", contract)?;
        Ok(self
            .query_one("select spawn_task_contract($1)", &[&text])?
            .get(0))
    }

    /// Record `decision` (`decision.recorded`) and return the record's
    /// event id; the same decision again returns the event already made.
    /// Refused when the caller may not record decisions, its subject does
    /// not exist, or it supersedes a decision that is not recorded or no
    /// longer in force.
    pub fn decision_record(&self, decision: &DecisionRecord) -> Result<i64, StoreError> {
        let text = canonical_text("decision", decision)?;
        Ok(self
            .query_one("select spawn_decision_record($1)", &[&text])?
            .get(0))
    }

    /// Store a delivered task's report sealed as `handoff`: the record's
    /// report is the handoff's summary and its commit the handoff's, beside
    /// the handoff and its digest. False when the task is not delivered (as
    /// [`Self::task_reported_with`]).
    pub fn task_reported_handoff(&self, handoff: &HandoffPacket) -> Result<bool, StoreError> {
        let (packet, digest) = handoff_args(handoff)?;
        let row = self.query_one(
            "select spawn_task_reported($1, $2, $3, $4, $5)",
            &[
                &handoff.task,
                &handoff.summary.as_str(),
                &handoff.commit.as_str(),
                &packet,
                &digest,
            ],
        )?;
        Ok(row.get(0))
    }

    /// Upsert a verified self-authenticating [`ChainBundle`] JSON for `task_id`
    /// along with its canonical `chain_digest` (`sha256:<64 hex>`) and the
    /// database clock timestamp from [`Self::now_ms`].
    pub fn save_chain_bundle(
        &self,
        task_id: i64,
        chain_digest: &str,
        bundle: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let sealed_at_ms = self.now_ms()?;
        self.execute(
            "insert into coord_chain_bundles (task, chain_digest, bundle, sealed_at_ms)
             values ($1, $2, $3, $4)
             on conflict (task) do update set
                 chain_digest = excluded.chain_digest,
                 bundle       = excluded.bundle,
                 sealed_at_ms = excluded.sealed_at_ms",
            &[&task_id, &chain_digest, bundle, &sealed_at_ms],
        )?;
        Ok(())
    }
}

/// A sealed handoff as a report's SQL takes it: its JSON, refused when it
/// holds credential-shaped text ([`credential_free`]: masked, it would be
/// another record), and the digest of its canonical bytes.
pub(crate) fn handoff_args(
    handoff: &HandoffPacket,
) -> Result<(serde_json::Value, String), StoreError> {
    let packet = unmasked("handoff", handoff)?;
    let digest = handoff
        .digest()
        .map_err(|error| refused("handoff", &error))?;
    Ok((packet, digest.to_string()))
}

/// Refused when `record` holds credential-shaped text, the check every
/// coordination writer makes (`unmasked`): a writer that keeps a
/// record's bytes anywhere else (the context store) makes it first, so
/// bytes the store would refuse are never kept.
pub fn credential_free<R: Serialize>(what: &str, record: &R) -> Result<(), StoreError> {
    unmasked(what, record).map(|_| ())
}

/// `record`'s canonical `spawn-context-v1` bytes, as the text SQL takes.
pub(crate) fn canonical_text<R: Canonical>(what: &str, record: &R) -> Result<String, StoreError> {
    unmasked(what, record)?;
    let bytes = record.encode().map_err(|error| refused(what, &error))?;
    String::from_utf8(bytes).map_err(|error| refused(what, &error))
}

/// `record`'s JSON, refused when it holds credential-shaped text. The store
/// masks the free text SQL writes into a record (objective 171), but a
/// coordination record's text is part of its digest: masked, it would be
/// another record. Its writer masks such text before sealing it.
fn unmasked<R: Serialize>(what: &str, record: &R) -> Result<serde_json::Value, StoreError> {
    let value = serde_json::to_value(record).map_err(|error| refused(what, &error))?;
    if masked_strings(&value) == value {
        Ok(value)
    } else {
        Err(StoreError::Rejected(format!(
            "the {what} holds credential-shaped text: mask it before it is sealed"
        )))
    }
}

fn refused(what: &str, error: &dyn std::fmt::Display) -> StoreError {
    StoreError::Rejected(format!("{what} refused: {error}"))
}

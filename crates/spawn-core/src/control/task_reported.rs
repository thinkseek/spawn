//! The `task.reported` payload and what its report carries
//! ([`ReportBody`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::coord_records::check_digest;
use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use crate::coord::{HandoffPacket, Sha256};

/// Payload for `task.reported`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskReportedRecord {
    /// Task ID being reported.
    pub id: i64,
    /// Structured or textual completion report submitted by the worker; a
    /// sealed handoff's summary when the record carries one.
    pub report: String,
    /// Optional candidate commit SHA associated with the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The dispatcher-sealed handoff the report summarizes, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Box<HandoffPacket>>,
    /// The digest of `handoff`'s canonical bytes, present with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_digest: Option<Sha256>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// What a `task.reported` record's report is: prose alone (every record
/// from before handoffs, and any report not sealed), or the summary of a
/// sealed [`HandoffPacket`]. The ledger keeps [`TaskReportedRecord`]'s wire
/// fields as written (an append-only log is never rewritten); this is the
/// one reading of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportBody<'a> {
    /// The report is prose, with no handoff.
    Prose,
    /// The report is the summary of this handoff.
    Packet {
        /// The sealed handoff.
        handoff: &'a HandoffPacket,
        /// Its digest.
        digest: Sha256,
    },
}

impl TaskReportedRecord {
    /// What the report carries ([`ReportBody`]). Refuses a handoff no
    /// writer records: one without its digest or a digest without it, a
    /// digest of other bytes, or a handoff of another task, whose summary is
    /// not the report or whose commit is not the record's.
    pub fn body(&self) -> Result<ReportBody<'_>, ControlRecordError> {
        let kind = ControlRecordKind::TaskReported.as_str();
        let (handoff, digest) = match (self.handoff.as_deref(), self.handoff_digest) {
            (None, None) => return Ok(ReportBody::Prose),
            (Some(handoff), Some(digest)) => (handoff, digest),
            (Some(_), None) | (None, Some(_)) => {
                return Err(invariant_err(
                    kind,
                    "`handoff` and `handoff_digest` are recorded together",
                ));
            }
        };
        check_digest(kind, "handoff", handoff, digest)?;
        if handoff.task != self.id {
            return Err(invariant_err(
                kind,
                format!("the handoff reports task {}, not {}", handoff.task, self.id),
            ));
        }
        if handoff.summary.as_str() != self.report {
            return Err(invariant_err(kind, "`report` is not the handoff's summary"));
        }
        if self.commit.as_deref() != Some(handoff.commit.as_str()) {
            return Err(invariant_err(kind, "`commit` is not the handoff's commit"));
        }
        Ok(ReportBody::Packet { handoff, digest })
    }
}

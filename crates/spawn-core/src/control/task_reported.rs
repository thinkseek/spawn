//! The `task.reported` payload and what its report carries.

use super::coord_records::check_digest;
use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use crate::coord::{HandoffPacket, Sha256};

record_struct! {
    /// Payload for `task.reported`.
    pub struct TaskReportedRecord {
        id: i64,
        report: String,
        opt commit: String,
        opt handoff: Box<HandoffPacket>,
        opt handoff_digest: Sha256,
    }
}

/// What a `task.reported` record's report is: prose alone or a sealed handoff.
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
    /// What the report carries ([`ReportBody`]).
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

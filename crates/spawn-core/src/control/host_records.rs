//! Integrator, host, execution, alert and deploy payloads of [`ControlRecord`](super::ControlRecord).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::vocab::{
    AdmissionKind, AdmissionMeasure, AlertVerdict, DeployBy, HostDiskState, HostEnvelopeState,
    HostJudgeState, InterruptionCause, RecoveryPath,
};

/// Parent/ancestor process entry recorded in [`IntegratorStartedRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessAncestor {
    /// Operating system process ID.
    pub pid: u64,
    /// Process executable name (`comm`).
    pub comm: String,
}

record_struct! {
    /// Payload for `integrator.started`.
    pub struct IntegratorStartedRecord {
        pid: u64,
        ppid: u64,
        opt_null parent_comm: String,
        ancestors: Vec<ProcessAncestor>,
        opt_null cwd: String,
        opt_null cgroup: String,
        gate: String,
        gate_from_env: bool,
        root: String,
        once: bool,
    }
}

record_struct! {
    /// Payload for `integrator.draining`, `integrator.drained`, and `integrator.drain_expired`.
    pub struct IntegratorDrainRecord {
        bound_s: u64,
        opt gates: Vec<i64>,
    }
}

record_struct! {
    /// Payload for `host.disk`.
    pub struct HostDiskRecord {
        path: String,
        state: HostDiskState,
        free_bytes: u64,
        opt label: String,
        opt warn_bytes: u64,
        opt floor_bytes: u64,
        opt reason: String,
    }
}

record_struct! {
    /// Payload for `host.envelope`.
    pub struct HostEnvelopeRecord {
        state: HostEnvelopeState,
        opt slice: String,
        opt memory_high: u64,
        opt memory_max: u64,
        opt cpu_weight: u64,
        opt execution_memory_high: u64,
        opt execution_memory_max: u64,
        opt execution_memory_swap_max: u64,
        opt gate_memory_high: u64,
        opt gate_memory_max: u64,
        opt gate_memory_swap_max: u64,
        opt error: String,
    }
}

record_struct! {
    /// Payload for `admission.waiting`.
    pub struct AdmissionWaitingRecord {
        kind: AdmissionKind,
        opt agent_id: String,
        opt session_id: String,
        opt command_id: i64,
        opt task: i64,
        envelope_bytes: u64,
        measure: AdmissionMeasure,
        measured_bytes: u64,
        threshold_bytes: u64,
    }
}

record_struct! {
    /// Payload for `admission.admitted`.
    pub struct AdmissionAdmittedRecord {
        kind: AdmissionKind,
        opt agent_id: String,
        opt session_id: String,
        opt command_id: i64,
        opt task: i64,
        envelope_bytes: u64,
        waited_ms: i64,
    }
}

record_struct! {
    /// Payload for `host.storage`.
    pub struct HostStorageRecord {
        archive_bytes: u64,
        archive_files: u64,
        projects_bytes: u64,
        projects_files: u64,
        opt database_bytes: u64,
    }
}

record_struct! {
    /// Payload for `host.core_lines`.
    pub struct HostCoreLinesRecord {
        values: BTreeMap<String, Value>,
    }
}

record_struct! {
    /// Payload for `host.storage_bytes`.
    pub struct HostStorageBytesRecord {
        sources: BTreeMap<String, Value>,
    }
}

record_struct! {
    /// Payload for `host.judge`.
    pub struct HostJudgeRecord {
        judge: String,
        state: HostJudgeState,
        opt error: String,
        opt first_failed_ms: i64,
        opt failed_calls: u64,
    }
}

record_struct! {
    /// Payload for `host.gc`.
    pub struct HostGcRecord {
        dry_run: bool,
        opt active_bridges: u64,
        stale_shards: u64,
        expired_queue_leases: u64,
        deleted_queue_rows: u64,
        deleted_remote_jobs: u64,
        opt node_sweep: Value,
    }
}

record_struct! {
    /// Payload for `host.messages_marked`.
    pub struct HostMessagesMarkedRecord {
        started_at_ms: i64,
    }
}

record_struct! {
    /// Payload for `host.loop_started`.
    pub struct HostLoopStartedRecord {
        boot_id: String,
        started_at_ms: i64,
    }
}

record_struct! {
    /// Payload for `self_heal.triggered`.
    pub struct SelfHealTriggeredRecord {
        fingerprint: String,
        kind: String,
        action: String,
        at_ms: i64,
    }
}

record_struct! {
    /// Payload for `execution.interrupted`.
    pub struct ExecutionInterruptedRecord {
        agent_id: String,
        session_id: String,
        execution_id: String,
        cause: InterruptionCause,
        path: RecoveryPath,
        attempt: u64,
        evidence: Value,
        opt_null due_ms: i64,
    }
}

record_struct! {
    /// Payload for `execution.cleared`.
    pub struct ExecutionClearedRecord {
        execution_id: String,
        session_id: String,
        opt cause: InterruptionCause,
        waited_ms: i64,
    }
}

record_struct! {
    /// Payload for `alert.fired`.
    pub struct AlertFiredRecord {
        key: String,
        kind: String,
        subject: String,
        opt text: String,
        opt notice: bool,
        opt evidence: Value,
    }
}

record_struct! {
    /// Payload for `alert.updated`.
    pub struct AlertUpdatedRecord {
        key: String,
        kind: String,
        subject: String,
        text: String,
        opt evidence: Value,
    }
}

record_struct! {
    /// Payload for `alert.judged`.
    pub struct AlertJudgedRecord {
        key: String,
        verdict: AlertVerdict,
    }
}

record_struct! {
    /// Payload for `alert.cleared`.
    pub struct AlertClearedRecord {
        key: String,
        kind: String,
        subject: String,
        opt evidence: Value,
    }
}

record_struct! {
    /// Payload for `deploy.finished`.
    pub struct DeployFinishedRecord {
        ok: bool,
        head: String,
        by: DeployBy,
        reason: String,
    }
}

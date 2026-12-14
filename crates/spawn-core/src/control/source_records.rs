//! Source payloads of [`ControlRecord`](super::ControlRecord).

use serde_json::Value;

record_struct! {
    /// Payload for `source.moved`.
    pub struct SourceMovedRecord {
        source: String,
        from: String,
        to: String,
        opt by: String,
        opt request: i64,
        opt_i64s missions,
        opt_i64s clear,
        opt_i64s without_baseline,
        opt judging: String,
    }
}

record_struct! {
    /// Payload for `source.held`.
    pub struct SourceHeldRecord {
        source: String,
        main: String,
        by: String,
        bound_s: u64,
        opt expires_ms: i64,
        opt renews: i64,
        opt reason: String,
    }
}

record_struct! {
    /// Payload for `source.released`.
    pub struct SourceReleasedRecord {
        source: String,
        hold: i64,
        opt by: String,
    }
}

record_struct! {
    /// Payload for `source.hold_expired`.
    pub struct SourceHoldExpiredRecord {
        source: String,
        hold: i64,
        opt expires_ms: i64,
        opt waiting: Vec<i64>,
    }
}

record_struct! {
    /// Payload for `source.push_requested`.
    pub struct SourcePushRequestedRecord {
        source: String,
        commit: String,
        #[serde(rename = "ref")]
        git_ref: String,
        opt by: String,
        opt gated: bool,
        opt urgent: bool,
        opt reason: String,
    }
}

record_struct! {
    /// Payload for `source.push_refused`.
    pub struct SourcePushRefusedRecord {
        request: i64,
        reason: String,
        opt source: String,
        opt commit: String,
        opt judging: String,
    }
}

record_struct! {
    /// Payload for `source.push_no_verdict`.
    pub struct SourcePushNoVerdictRecord {
        request: i64,
        opt reason: String,
        opt log: String,
        opt judging: String,
    }
}

record_struct! {
    /// Payload for `source.main_red`.
    pub struct SourceMainRedRecord {
        source: String,
        main: String,
        scenario: String,
        failures: Vec<Value>,
        task: i64,
        opt alert: bool,
    }
}

record_struct! {
    /// Payload for `source.main_probe`.
    pub struct SourceMainProbeRecord {
        source: String,
        main: String,
        task: i64,
        probe_ms: i64,
    }
}

record_struct! {
    /// Payload for `source.main_green`.
    pub struct SourceMainGreenRecord {
        source: String,
        scenario: String,
        opt main: String,
        opt since_ms: i64,
        opt red_main: String,
    }
}

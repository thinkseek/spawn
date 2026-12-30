#![forbid(unsafe_code)]
// Verified zero-unsafe Rust binding for `spec/cairn/canary_routing.ca` (`unit spawn.canary_routing v1`).
// Keep in 1:1 lockstep with `spec/cairn/canary_routing.ca` (cairnc not present in host PATH).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnCanaryRoutingCanaryVerdict {
    CanaryAllowed = 0,
    RejectInteractive = 1,
    RejectTargetL3 = 2,
    RejectIntervalOff = 3,
    RejectNotRoutable = 4,
    RejectCooling = 5,
    RejectGradeMismatch = 6,
    RejectInFlight = 7,
    RejectEvidenceSufficient = 8,
    RejectIntervalNotElapsed = 9,
}

#[cfg(test)]
impl SpawnCanaryRoutingCanaryVerdict {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::CanaryAllowed),
            1 => ::core::option::Option::Some(Self::RejectInteractive),
            2 => ::core::option::Option::Some(Self::RejectTargetL3),
            3 => ::core::option::Option::Some(Self::RejectIntervalOff),
            4 => ::core::option::Option::Some(Self::RejectNotRoutable),
            5 => ::core::option::Option::Some(Self::RejectCooling),
            6 => ::core::option::Option::Some(Self::RejectGradeMismatch),
            7 => ::core::option::Option::Some(Self::RejectInFlight),
            8 => ::core::option::Option::Some(Self::RejectEvidenceSufficient),
            9 => ::core::option::Option::Some(Self::RejectIntervalNotElapsed),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryPresetReadiness {
    Ready,
    NotRoutable,
    Cooling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanaryAdmissibilityInput {
    pub target_grade: i32,
    pub preset_grade: i32,
    pub urgency_async: bool,
    pub reprobe_interval_ms: i64,
    pub elapsed_ms: i64,
    pub in_flight: i32,
    pub peer_evidence_sufficient: bool,
    pub preset_readiness: CanaryPresetReadiness,
}

pub fn spawn_canary_routing_canary_context_allowed(
    target_grade: i32,
    urgency_async: bool,
    reprobe_interval_ms: i64,
) -> bool {
    if !urgency_async {
        return false;
    }
    if !(1..=2).contains(&target_grade) {
        return false;
    }
    if reprobe_interval_ms <= 0i64 || reprobe_interval_ms == i64::MAX {
        return false;
    }
    true
}

pub fn spawn_canary_routing_decide_canary_admissibility(
    input: CanaryAdmissibilityInput,
) -> SpawnCanaryRoutingCanaryVerdict {
    if !input.urgency_async {
        return SpawnCanaryRoutingCanaryVerdict::RejectInteractive;
    }
    if !(1..=2).contains(&input.target_grade) {
        return SpawnCanaryRoutingCanaryVerdict::RejectTargetL3;
    }
    if input.reprobe_interval_ms <= 0i64 || input.reprobe_interval_ms == i64::MAX {
        return SpawnCanaryRoutingCanaryVerdict::RejectIntervalOff;
    }
    match input.preset_readiness {
        CanaryPresetReadiness::NotRoutable => {
            return SpawnCanaryRoutingCanaryVerdict::RejectNotRoutable;
        }
        CanaryPresetReadiness::Cooling => {
            return SpawnCanaryRoutingCanaryVerdict::RejectCooling;
        }
        CanaryPresetReadiness::Ready => {}
    }
    if input.preset_grade != input.target_grade {
        return SpawnCanaryRoutingCanaryVerdict::RejectGradeMismatch;
    }
    if input.in_flight != 0 {
        return SpawnCanaryRoutingCanaryVerdict::RejectInFlight;
    }
    if input.peer_evidence_sufficient {
        return SpawnCanaryRoutingCanaryVerdict::RejectEvidenceSufficient;
    }
    if input.elapsed_ms < input.reprobe_interval_ms {
        return SpawnCanaryRoutingCanaryVerdict::RejectIntervalNotElapsed;
    }
    SpawnCanaryRoutingCanaryVerdict::CanaryAllowed
}

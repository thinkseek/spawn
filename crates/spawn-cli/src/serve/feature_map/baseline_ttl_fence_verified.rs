#![forbid(unsafe_code)]
// Verified zero-unsafe Rust binding for `spec/cairn/baseline_ttl_fence.ca`
// (`unit spawn.baseline_ttl_fence v1`).
// Generated manually in 1:1 lockstep with `spec/cairn/baseline_ttl_fence.ca`
// because `cairnc` is not installed in this environment; re-emit with
// `cairnc verify` + `--emit-rust` when available.

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnBaselineTtlFenceBaselineTtlState {
    Fresh = 0,
    RollbackGrace = 1,
    Expired = 2,
    MissingTimestamp = 3,
}

#[cfg(test)]
impl SpawnBaselineTtlFenceBaselineTtlState {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::Fresh),
            1 => ::core::option::Option::Some(Self::RollbackGrace),
            2 => ::core::option::Option::Some(Self::Expired),
            3 => ::core::option::Option::Some(Self::MissingTimestamp),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnBaselineTtlFenceBaselineTtlVerdict {
    Fresh = 0,
    RollbackGrace = 1,
    Expired = 2,
    MissingTimestamp = 3,
    RejectFutureSkew = 4,
    RejectNonPositiveTimestamp = 5,
}

#[cfg(test)]
impl SpawnBaselineTtlFenceBaselineTtlVerdict {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::Fresh),
            1 => ::core::option::Option::Some(Self::RollbackGrace),
            2 => ::core::option::Option::Some(Self::Expired),
            3 => ::core::option::Option::Some(Self::MissingTimestamp),
            4 => ::core::option::Option::Some(Self::RejectFutureSkew),
            5 => ::core::option::Option::Some(Self::RejectNonPositiveTimestamp),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

pub const fn spawn_baseline_ttl_fence_max_future_clock_skew_ms() -> i64 {
    300_000_i64
}

pub fn spawn_baseline_ttl_fence_saturating_add_ms(a: i64, b: i64) -> i64 {
    if b > 0i64 && a > 9_223_372_036_854_775_807_i64.wrapping_sub(b) {
        return 9_223_372_036_854_775_807_i64;
    }
    if b < 0i64
        && a < 9_223_372_036_854_775_807_i64
            .wrapping_neg()
            .wrapping_sub(1i64)
            .wrapping_sub(b)
    {
        return 9_223_372_036_854_775_807_i64
            .wrapping_neg()
            .wrapping_sub(1i64);
    }
    a.wrapping_add(b)
}

pub fn spawn_baseline_ttl_fence_saturating_sub_ms(a: i64, b: i64) -> i64 {
    if b > 0i64
        && a < 9_223_372_036_854_775_807_i64
            .wrapping_neg()
            .wrapping_sub(1i64)
            .wrapping_add(b)
    {
        return 9_223_372_036_854_775_807_i64
            .wrapping_neg()
            .wrapping_sub(1i64);
    }
    if b < 0i64 && a > 9_223_372_036_854_775_807_i64.wrapping_add(b) {
        return 9_223_372_036_854_775_807_i64;
    }
    a.wrapping_sub(b)
}

pub fn spawn_baseline_ttl_fence_clamp_future_skew_ms(configured_ms: i64) -> i64 {
    if configured_ms <= 0i64 {
        return 0i64;
    }
    if configured_ms >= 300_000_i64 {
        return 300_000_i64;
    }
    configured_ms
}

pub fn spawn_baseline_ttl_fence_compute_expires_at_ms(issued_at_ms: i64, ttl_ms: i64) -> i64 {
    if ttl_ms <= 0i64 {
        return issued_at_ms;
    }
    spawn_baseline_ttl_fence_saturating_add_ms(issued_at_ms, ttl_ms)
}

pub fn spawn_baseline_ttl_fence_compute_rollback_grace_until_ms(
    deploy_at_ms: i64,
    rollback_grace_ms: i64,
) -> i64 {
    if rollback_grace_ms <= 0i64 {
        return deploy_at_ms;
    }
    spawn_baseline_ttl_fence_saturating_add_ms(deploy_at_ms, rollback_grace_ms)
}

#[cfg(test)]
pub fn spawn_baseline_ttl_fence_verdict_is_live_eligible(
    verdict: SpawnBaselineTtlFenceBaselineTtlVerdict,
) -> bool {
    match verdict {
        SpawnBaselineTtlFenceBaselineTtlVerdict::Fresh
        | SpawnBaselineTtlFenceBaselineTtlVerdict::RollbackGrace => true,
        SpawnBaselineTtlFenceBaselineTtlVerdict::Expired
        | SpawnBaselineTtlFenceBaselineTtlVerdict::MissingTimestamp
        | SpawnBaselineTtlFenceBaselineTtlVerdict::RejectFutureSkew
        | SpawnBaselineTtlFenceBaselineTtlVerdict::RejectNonPositiveTimestamp => false,
    }
}

pub fn spawn_baseline_ttl_fence_decide_baseline_ttl(
    has_issued: bool,
    issued_at_ms: i64,
    now_ms: i64,
    ttl_ms: i64,
    max_future_skew_ms: i64,
) -> SpawnBaselineTtlFenceBaselineTtlVerdict {
    if !has_issued {
        return SpawnBaselineTtlFenceBaselineTtlVerdict::MissingTimestamp;
    }
    if issued_at_ms <= 0i64 || now_ms <= 0i64 {
        return SpawnBaselineTtlFenceBaselineTtlVerdict::RejectNonPositiveTimestamp;
    }
    let skew = spawn_baseline_ttl_fence_clamp_future_skew_ms(max_future_skew_ms);
    if issued_at_ms > spawn_baseline_ttl_fence_saturating_add_ms(now_ms, skew) {
        return SpawnBaselineTtlFenceBaselineTtlVerdict::RejectFutureSkew;
    }
    if ttl_ms <= 0i64 {
        return SpawnBaselineTtlFenceBaselineTtlVerdict::Expired;
    }
    let expires_at_ms = spawn_baseline_ttl_fence_compute_expires_at_ms(issued_at_ms, ttl_ms);
    if now_ms <= expires_at_ms {
        return SpawnBaselineTtlFenceBaselineTtlVerdict::Fresh;
    }
    SpawnBaselineTtlFenceBaselineTtlVerdict::Expired
}

pub fn spawn_baseline_ttl_fence_check_rollback_grace(
    now_ms: i64,
    deploy_at_ms: i64,
    rollback_grace_ms: i64,
    max_future_skew_ms: i64,
    rollback_anchor_eligible: bool,
) -> bool {
    if !rollback_anchor_eligible
        || rollback_grace_ms <= 0i64
        || deploy_at_ms <= 0i64
        || now_ms <= 0i64
    {
        return false;
    }
    let skew = spawn_baseline_ttl_fence_clamp_future_skew_ms(max_future_skew_ms);
    let grace_start_ms = spawn_baseline_ttl_fence_saturating_sub_ms(deploy_at_ms, skew);
    let grace_until_ms =
        spawn_baseline_ttl_fence_compute_rollback_grace_until_ms(deploy_at_ms, rollback_grace_ms);
    now_ms >= grace_start_ms && now_ms <= grace_until_ms
}

pub fn spawn_baseline_ttl_fence_apply_rollback_grace(
    base: SpawnBaselineTtlFenceBaselineTtlVerdict,
    grace_active: bool,
) -> SpawnBaselineTtlFenceBaselineTtlVerdict {
    if base == SpawnBaselineTtlFenceBaselineTtlVerdict::Expired && grace_active {
        return SpawnBaselineTtlFenceBaselineTtlVerdict::RollbackGrace;
    }
    base
}

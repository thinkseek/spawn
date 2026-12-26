//! Formally verified L0 `tmpfs` gate budget kernel shared with `spawn-node`.
//! Source of truth: `spec/cairn/l0_budget.ca` (`spec/cairn/l0_budget.proof.json`).

#[rustfmt::skip]
mod cairn_verified;

/// Resolved scheduler L0 charge and outer `tmpfs` mount size (MiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L0Budget {
    /// Total scheduler L0 charge including host headroom (MiB).
    pub charge_mb: i64,
    /// Actual mounted usable `tmpfs` size (MiB).
    pub mount_mb: i64,
}

/// Mounted usable `tmpfs` MiB for `grant_mb` total L0 charge and `headroom_mb`.
#[must_use]
pub fn usable_tmpfs_mb(grant_mb: i64, headroom_mb: i64) -> i64 {
    let h = headroom_mb.max(0);
    match (i32::try_from(grant_mb), i32::try_from(h)) {
        (Ok(g), Ok(h32)) => i64::from(cairn_verified::spawn_l0_budget_usable_tmpfs_mb(g, h32)),
        _ if h > 0 && grant_mb > h => grant_mb - h,
        _ => grant_mb,
    }
}

/// Total L0 charge required to deliver `usable_mb` mounted MiB with `headroom_mb`.
#[must_use]
pub fn grant_for_usable_mb(usable_mb: i64, headroom_mb: i64) -> i64 {
    let h = headroom_mb.max(0);
    if let (Ok(u), Ok(h32)) = (i32::try_from(usable_mb), i32::try_from(h))
        && (h32 == 0 || u <= h32 || u <= i32::MAX - h32)
    {
        return i64::from(cairn_verified::spawn_l0_budget_grant_for_usable_mb(u, h32));
    }
    if h == 0 || usable_mb <= h {
        usable_mb
    } else {
        usable_mb.saturating_add(h)
    }
}

/// Reports whether a free-space floor of `floor_gb` GiB exceeds `cap_mb` MiB.
#[must_use]
pub fn floor_over_cap(floor_gb: i64, cap_mb: i64) -> bool {
    match (i32::try_from(floor_gb), i32::try_from(cap_mb)) {
        (Ok(f), Ok(c)) => cairn_verified::spawn_l0_budget_floor_over_cap(f, c),
        _ => floor_gb > cap_mb / 1024,
    }
}

/// Fits `SPAWN_GATE_MIN_FREE_GB` against mounted usable MiB.
#[must_use]
pub fn fitted_min_free_gb(grant_mb: i64, headroom_mb: i64, default_floor_gb: i64) -> i64 {
    let h = headroom_mb.max(0);
    if let (Ok(g), Ok(h32), Ok(d)) = (
        i32::try_from(grant_mb),
        i32::try_from(h),
        i32::try_from(default_floor_gb),
    ) {
        return i64::from(cairn_verified::spawn_l0_budget_fitted_min_free_gb(
            g, h32, d,
        ));
    }
    default_floor_gb.min((usable_tmpfs_mb(grant_mb, h) / 1024 / 2).max(1))
}

/// Derives the auto gate `tmpfs` ceiling from `tmpfs_budget_mb`.
#[must_use]
pub fn auto_gate_cap_mb(tmpfs_budget_mb: i64) -> i64 {
    match i32::try_from(tmpfs_budget_mb) {
        Ok(b) => i64::from(cairn_verified::spawn_l0_budget_auto_gate_cap_mb(b)),
        Err(_) if tmpfs_budget_mb >= 12_288 => tmpfs_budget_mb - 4_096,
        Err(_) => 16_384,
    }
}

/// Computes adaptive L0 gate grant (MiB, 4096-aligned in `[4096, 262144]`).
#[must_use]
pub fn adaptive_gate_grant_mb(max_peak_mb: i64, max_overflow_req_mb: i64, headroom_mb: i64) -> i64 {
    let pos_i32 = |v: i64| {
        if v <= 0 {
            0
        } else {
            i32::try_from(v).unwrap_or(i32::MAX)
        }
    };
    i64::from(cairn_verified::spawn_l0_budget_adaptive_gate_grant_mb(
        pos_i32(max_peak_mb),
        pos_i32(max_overflow_req_mb),
        pos_i32(headroom_mb),
    ))
}

/// Resolves scheduler charge and mounted `tmpfs` size for an L0 gate.
#[must_use]
pub fn resolve_l0_budget(cost_mb: Option<i64>, cap_mb: i64) -> L0Budget {
    let has_cost = cost_mb.is_some_and(|v| v > 0);
    let c_val = cost_mb.unwrap_or(0);
    if let (Ok(c32), Ok(cap32)) = (i32::try_from(c_val), i32::try_from(cap_mb))
        && (has_cost || cap32 <= i32::MAX - 4_096)
    {
        let out = cairn_verified::spawn_l0_budget_resolve_l0_budget(has_cost, c32, cap32);
        return L0Budget {
            charge_mb: i64::from(out.charge_mb),
            mount_mb: i64::from(out.mount_mb),
        };
    }
    if has_cost {
        L0Budget {
            charge_mb: c_val,
            mount_mb: cap_mb.min(usable_tmpfs_mb(c_val, 4_096)),
        }
    } else {
        L0Budget {
            charge_mb: cap_mb.saturating_add(4_096),
            mount_mb: cap_mb,
        }
    }
}

//! Formally verified L0 `tmpfs` gate budget kernel shared across
//! `thinkseek/spawn` (Rust) and `thinkseek/spawn-node` (Go `CGO_ENABLED=0`).
//!
//! Source of truth: `spec/cairn/l0_budget.ca` (proved by `cairnc` / `z3`,
//! cryptographic proof in `spec/cairn/l0_budget.proof.json`).

mod cairn_verified;

/// Resolved scheduler budget charge and outer `tmpfs` mount size (MiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L0Budget {
    /// Total scheduler L0 charge including host headroom (MiB).
    pub charge_mb: i64,
    /// Actual mounted usable `tmpfs` size (MiB).
    pub mount_mb: i64,
}

fn as_i32(v: i64) -> Option<i32> {
    i32::try_from(v).ok()
}

/// Mounted usable `tmpfs` MiB for a grant carrying `grant_mb` total L0 charge
/// and `headroom_mb` per-gate host headroom.
#[must_use]
pub fn usable_tmpfs_mb(grant_mb: i64, headroom_mb: i64) -> i64 {
    let h = headroom_mb.max(0);
    if let (Some(g), Some(h32)) = (as_i32(grant_mb), as_i32(h)) {
        return i64::from(cairn_verified::spawn_l0_budget_usable_tmpfs_mb(g, h32));
    }
    if h > 0 && grant_mb > h {
        grant_mb - h
    } else {
        grant_mb
    }
}

/// Total L0 scheduler charge needed to deliver `usable_mb` mounted usable MiB
/// with `headroom_mb` host headroom.
#[must_use]
pub fn grant_for_usable_mb(usable_mb: i64, headroom_mb: i64) -> i64 {
    let h = headroom_mb.max(0);
    if let (Some(u), Some(h32)) = (as_i32(usable_mb), as_i32(h))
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
    if let (Some(f), Some(c)) = (as_i32(floor_gb), as_i32(cap_mb)) {
        return cairn_verified::spawn_l0_budget_floor_over_cap(f, c);
    }
    floor_gb > cap_mb / 1024
}

/// Fits `SPAWN_GATE_MIN_FREE_GB` against mounted usable MiB so grants right
/// above `headroom_mb` never abort on `spawn-node` with `floor_over_cap`.
#[must_use]
pub fn fitted_min_free_gb(grant_mb: i64, headroom_mb: i64, default_floor_gb: i64) -> i64 {
    let h = headroom_mb.max(0);
    if let (Some(g), Some(h32), Some(d)) = (as_i32(grant_mb), as_i32(h), as_i32(default_floor_gb))
    {
        return i64::from(cairn_verified::spawn_l0_budget_fitted_min_free_gb(
            g, h32, d,
        ));
    }
    let usable = usable_tmpfs_mb(grant_mb, h);
    default_floor_gb.min((usable / 1024 / 2).max(1))
}

/// Derives the effective gate `tmpfs` ceiling from `tmpfs_budget_mb` when
/// `gate_cap_mb == 0` (auto).
#[must_use]
pub fn auto_gate_cap_mb(tmpfs_budget_mb: i64) -> i64 {
    if let Some(b) = as_i32(tmpfs_budget_mb) {
        return i64::from(cairn_verified::spawn_l0_budget_auto_gate_cap_mb(b));
    }
    if tmpfs_budget_mb >= 12_288 {
        tmpfs_budget_mb - 4_096
    } else {
        16_384
    }
}

/// Computes the adaptive L0 gate grant (MiB, 4096-aligned in `[4096, 262144]`)
/// from peak usage and overflow history (`<= 0` means no sample).
#[must_use]
pub fn adaptive_gate_grant_mb(
    max_peak_mb: i64,
    max_overflow_req_mb: i64,
    headroom_mb: i64,
) -> i64 {
    let clamp_pos = |v: i64| -> i32 {
        if v <= 0 {
            0
        } else {
            i32::try_from(v).unwrap_or(i32::MAX)
        }
    };
    let h = if headroom_mb <= 0 {
        0
    } else {
        i32::try_from(headroom_mb).unwrap_or(i32::MAX)
    };
    i64::from(cairn_verified::spawn_l0_budget_adaptive_gate_grant_mb(
        clamp_pos(max_peak_mb),
        clamp_pos(max_overflow_req_mb),
        h,
    ))
}

/// Resolves scheduler charge and mounted `tmpfs` size for an L0 gate.
#[must_use]
pub fn resolve_l0_budget(cost_mb: Option<i64>, cap_mb: i64) -> L0Budget {
    let has_cost = cost_mb.is_some_and(|v| v > 0);
    let c_val = cost_mb.unwrap_or(0);
    if let (Some(c32), Some(cap32)) = (as_i32(c_val), as_i32(cap_mb))
        && (has_cost || cap32 <= i32::MAX - 4_096)
    {
        let out = cairn_verified::spawn_l0_budget_resolve_l0_budget(has_cost, c32, cap32);
        return L0Budget {
            charge_mb: i64::from(out.charge_mb),
            mount_mb: i64::from(out.mount_mb),
        };
    }
    if has_cost {
        let usable = usable_tmpfs_mb(c_val, 4_096);
        L0Budget {
            charge_mb: c_val,
            mount_mb: cap_mb.min(usable),
        }
    } else {
        L0Budget {
            charge_mb: cap_mb.saturating_add(4_096),
            mount_mb: cap_mb,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cairn_l0_budget_cross_repo_invariants_hold() {
        for grant in [4_096, 8_192, 12_288, 16_384, 20_480, 40_960, 81_920] {
            let floor = fitted_min_free_gb(grant, 4_096, 8);
            let usable = usable_tmpfs_mb(grant, 4_096);
            assert!(!floor_over_cap(floor, usable), "grant={grant}");
            assert_eq!(
                usable_tmpfs_mb(grant_for_usable_mb(usable, 4_096), 4_096),
                usable
            );
        }
        assert_eq!(auto_gate_cap_mb(983_040), 978_944);
        assert_eq!(auto_gate_cap_mb(12_288), 8_192);
        assert_eq!(auto_gate_cap_mb(12_287), 16_384);
        assert_eq!(
            resolve_l0_budget(Some(40_960), 49_152),
            L0Budget {
                charge_mb: 40_960,
                mount_mb: 36_864
            }
        );
        assert_eq!(
            resolve_l0_budget(None, 36_864),
            L0Budget {
                charge_mb: 40_960,
                mount_mb: 36_864
            }
        );
        assert_eq!(adaptive_gate_grant_mb(0, 0, 4_096), 81_920);
        assert_eq!(adaptive_gate_grant_mb(0, 4_096, 4_096), 12_288);
        assert_eq!(adaptive_gate_grant_mb(0, 8_192, 4_096), 12_288);
        assert_eq!(adaptive_gate_grant_mb(2_023, 0, 4_096), 12_288);
    }
}

use spawn_core::l0_budget::{
    L0Budget, adaptive_gate_grant_mb, auto_gate_cap_mb, fitted_min_free_gb, floor_over_cap,
    grant_for_usable_mb, resolve_l0_budget, usable_tmpfs_mb,
};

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

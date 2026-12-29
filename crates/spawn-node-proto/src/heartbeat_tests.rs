use super::*;

fn base_beat() -> Beat {
    Beat {
        v: VERSION,
        cell_id: "c0".to_string(),
        state: NodeState::Idle,
        spec_sha256: "a".repeat(64),
        capacities: OrderedMap::default(),
        tmpfs_budget_mb: Pool {
            free: 16,
            total: 16,
        },
        scratch_budget_mb: None,
        leases: Vec::new(),
        lease_results_pending: Vec::new(),
        warm_bases: Vec::new(),
        load1_milli: None,
        cpu_pct_tenths: None,
        power: None,
        edge: Edge::Timer,
        build_sha: None,
        node_version: None,
        unready_reasons: Vec::new(),
        mem_total_bytes: None,
        mem_avail_bytes: None,
        ephemeral_ram_budget_bytes: None,
        disks: Vec::new(),
        root_disk_misuse: None,
        upgrade: None,
        guardian: None,
        gate_toolchain: None,
        local_quotas: Vec::new(),
    }
}

fn guardian() -> GuardianBeat {
    GuardianBeat {
        enabled: true,
        state: "live".to_string(),
        mode: Some("resident".to_string()),
        agent_id: Some("agent_guardian".to_string()),
        session_id: Some("session_guardian".to_string()),
        terminal_local: Some("t1".to_string()),
        engine: Some("claude".to_string()),
        model: Some("model".to_string()),
        primary_engine: Some("claude".to_string()),
        primary_model: Some("model".to_string()),
        fallback: false,
        fallback_reason: None,
        switches: None,
        pool_size: Some(1),
        healthy_candidates: Some(1),
        candidates: vec!["c".repeat(MAX_GUARDIAN_CANDIDATE_LEN); MAX_GUARDIAN_BEAT_CANDIDATES],
        pid: Some(1),
        restarts: 0,
        last_error: Some("e".repeat(MAX_GUARDIAN_ERROR_LEN)),
        activity: Some("a".repeat(MAX_GUARDIAN_ACTIVITY_CHARS)),
        screen_preview: Some(vec![
            "s".repeat(MAX_GUARDIAN_SCREEN_PREVIEW_LINE_CHARS);
            crate::terminal_bridge::MAX_SCREEN_PREVIEW_LINES
        ]),
        updated_at_ms: Some(1),
    }
}

#[test]
fn to_bytes_drops_screen_preview_before_candidates() {
    let cap = Limit::Beat.bytes();
    let mut beat = base_beat();
    beat.guardian = Some(guardian());
    if let Some(g) = beat.guardian.as_mut() {
        g.screen_preview = None;
        // Keep activity/last_error at their small configured values.
    }
    let lease = Lease {
        job_id: "job-000001".to_string(),
        lease_epoch: 1,
        phase: None,
        elapsed_s: None,
    };
    while json::to_vec(&beat).len() < cap - 700 {
        let mut next = lease.clone();
        next.job_id = format!("job-{:06}", beat.leases.len() + 1);
        beat.leases.push(next);
    }
    if let Some(g) = beat.guardian.as_mut() {
        g.screen_preview = Some(vec![
            "s".repeat(MAX_GUARDIAN_SCREEN_PREVIEW_LINE_CHARS);
            crate::terminal_bridge::MAX_SCREEN_PREVIEW_LINES
        ]);
    }
    assert!(json::to_vec(&beat).len() > cap);
    let bytes = beat.to_bytes().expect("trimmed beat fits");
    let parsed = Beat::parse(&bytes).expect("trimmed beat parses");
    let parsed_guardian = parsed.guardian.expect("guardian stays present");
    assert!(parsed_guardian.screen_preview.is_none());
    assert_eq!(
        parsed_guardian.candidates.len(),
        MAX_GUARDIAN_BEAT_CANDIDATES
    );
}

#[test]
fn to_bytes_completes_full_trimming_ladder_for_valid_oversized_beat() {
    let cap = Limit::Beat.bytes();
    let mut beat = base_beat();
    let mut g = guardian();
    g.screen_preview = None;
    g.candidates.clear();
    beat.guardian = Some(g);
    let lease = Lease {
        job_id: "job-000001".to_string(),
        lease_epoch: 1,
        phase: None,
        elapsed_s: None,
    };
    while json::to_vec(&beat).len() <= cap {
        let mut next = lease.clone();
        next.job_id = format!("job-{:06}", beat.leases.len() + 1);
        beat.leases.push(next);
    }
    if let Some(g) = beat.guardian.as_mut() {
        g.screen_preview = Some(vec![
            "s".repeat(MAX_GUARDIAN_SCREEN_PREVIEW_LINE_CHARS);
            crate::terminal_bridge::MAX_SCREEN_PREVIEW_LINES
        ]);
        g.candidates = vec!["c".repeat(MAX_GUARDIAN_CANDIDATE_LEN); MAX_GUARDIAN_BEAT_CANDIDATES];
    }
    for i in 0..MAX_BEAT_DISKS {
        beat.disks.push(Disk {
            mount_point: format!("/m{i}/{}", "x".repeat(200)),
            fs_type: "ext4".to_string(),
            role: MountRole::Other,
            read_only: false,
            total_bytes: 100,
            avail_bytes: 50,
            used_pct: 50,
        });
    }
    for i in 0..MAX_LOCAL_QUOTAS {
        beat.local_quotas.push(LocalQuotaBeat {
            engine: "codex".to_string(),
            profile: format!("profile-{i}-{}", "p".repeat(40)),
            family: "codex".to_string(),
            remaining_pct: Some(50),
            five_hour_pct: None,
            weekly_pct: None,
            disabled: false,
            reset_at_ms: None,
            five_hour_reset_at_ms: None,
            weekly_reset_at_ms: None,
            account_fp: Some("0123456789abcdef".to_string()),
            account_label: Some("ab***".to_string()),
            probed_at_ms: 1,
        });
    }
    assert!(json::to_vec(&beat).len() > cap);
    let bytes = beat.to_bytes().expect("oversized valid beat trims to fit");
    assert!(bytes.len() <= cap);
    let parsed = Beat::parse(&bytes).expect("trimmed beat parses");
    assert!(parsed.local_quotas.is_empty());
    assert!(parsed.disks.is_empty());
    let parsed_guardian = parsed.guardian.expect("guardian remains");
    assert!(parsed_guardian.screen_preview.is_none());
    assert!(parsed_guardian.candidates.is_empty());
    assert!(parsed_guardian.activity.is_none());
    assert!(parsed_guardian.last_error.is_none());
}

#[test]
fn guardian_activity_and_preview_reject_controls() {
    let mut g = guardian();
    g.activity = Some("a\u{009b}b".to_string());
    let mut beat = base_beat();
    beat.guardian = Some(g);
    assert_eq!(
        beat.validate().unwrap_err(),
        Error::Body("guardian.activity")
    );
    for line in ["ok\u{1b}[31m", "ok\tbad"] {
        let mut g = guardian();
        g.screen_preview = Some(vec![line.to_string()]);
        let mut beat = base_beat();
        beat.guardian = Some(g);
        assert_eq!(
            beat.validate().unwrap_err(),
            Error::Body("guardian.screen_preview")
        );
    }
}

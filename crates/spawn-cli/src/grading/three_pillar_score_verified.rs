#![forbid(unsafe_code)]
// Verified zero-unsafe Rust binding for `spec/cairn/three_pillar_score.ca`
// (`unit spawn.three_pillar_score v1`).
// Generated manually in 1:1 lockstep with `spec/cairn/three_pillar_score.ca`
// because `cairnc` is not installed in this environment; re-emit with
// `cairnc verify` + `--emit-rust` when available.

#[inline]
fn cairn_i64_div(a: i64, b: i64) -> i64 {
    if b == 0 { 0 } else { a.wrapping_div(b) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnThreePillarScoreDifficulty {
    DiffL1 = 0,
    DiffL2 = 1,
    DiffL3 = 2,
}

#[cfg(test)]
impl SpawnThreePillarScoreDifficulty {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::DiffL1),
            1 => ::core::option::Option::Some(Self::DiffL2),
            2 => ::core::option::Option::Some(Self::DiffL3),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnThreePillarScoreUrgency {
    Interactive = 0,
    Async = 1,
}

#[cfg(test)]
impl SpawnThreePillarScoreUrgency {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::Interactive),
            1 => ::core::option::Option::Some(Self::Async),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnThreePillarScorePillarId {
    Performance = 0,
    Stability = 1,
    Resource = 2,
}

#[cfg(test)]
impl SpawnThreePillarScorePillarId {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::Performance),
            1 => ::core::option::Option::Some(Self::Stability),
            2 => ::core::option::Option::Some(Self::Resource),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum SpawnThreePillarScoreRsiMode {
    FloorRaising = 0,
    CeilingRaising = 1,
}

#[cfg(test)]
impl SpawnThreePillarScoreRsiMode {
    pub const fn from_i32(v: i32) -> ::core::option::Option<Self> {
        match v {
            0 => ::core::option::Option::Some(Self::FloorRaising),
            1 => ::core::option::Option::Some(Self::CeilingRaising),
            _ => ::core::option::Option::None,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

pub fn spawn_three_pillar_score_clamp_score(raw: i64) -> i64 {
    if raw <= 0i64 {
        return 0i64;
    }
    if raw >= 100i64 {
        return 100i64;
    }
    raw
}

pub fn spawn_three_pillar_score_comfort_secs(
    diff: SpawnThreePillarScoreDifficulty,
    urgency: SpawnThreePillarScoreUrgency,
) -> i64 {
    match urgency {
        SpawnThreePillarScoreUrgency::Interactive => match diff {
            SpawnThreePillarScoreDifficulty::DiffL1 => 120i64,
            SpawnThreePillarScoreDifficulty::DiffL2 => 180i64,
            SpawnThreePillarScoreDifficulty::DiffL3 => 240i64,
        },
        SpawnThreePillarScoreUrgency::Async => match diff {
            SpawnThreePillarScoreDifficulty::DiffL1 => 240i64,
            SpawnThreePillarScoreDifficulty::DiffL2 => 360i64,
            SpawnThreePillarScoreDifficulty::DiffL3 => 480i64,
        },
    }
}

pub fn spawn_three_pillar_score_half_scale_secs(
    diff: SpawnThreePillarScoreDifficulty,
    urgency: SpawnThreePillarScoreUrgency,
) -> i64 {
    match urgency {
        SpawnThreePillarScoreUrgency::Interactive => match diff {
            SpawnThreePillarScoreDifficulty::DiffL1 => 140i64,
            SpawnThreePillarScoreDifficulty::DiffL2 => 200i64,
            SpawnThreePillarScoreDifficulty::DiffL3 => 300i64,
        },
        SpawnThreePillarScoreUrgency::Async => match diff {
            SpawnThreePillarScoreDifficulty::DiffL1 => 280i64,
            SpawnThreePillarScoreDifficulty::DiffL2 => 400i64,
            SpawnThreePillarScoreDifficulty::DiffL3 => 600i64,
        },
    }
}

pub fn spawn_three_pillar_score_clamp_latency_secs(raw: i64) -> i64 {
    if raw <= 0i64 {
        return 0i64;
    }
    if raw >= 700_000_000_000_000_000i64 {
        return 700_000_000_000_000_000i64;
    }
    raw
}

pub fn spawn_three_pillar_score_effective_latency_secs(
    urgency: SpawnThreePillarScoreUrgency,
    non_gate_secs: i64,
    gate_wait_secs: i64,
    gate_exec_secs: i64,
) -> i64 {
    let ng = spawn_three_pillar_score_clamp_latency_secs(non_gate_secs);
    let gw = spawn_three_pillar_score_clamp_latency_secs(gate_wait_secs);
    let ge = spawn_three_pillar_score_clamp_latency_secs(gate_exec_secs);
    match urgency {
        SpawnThreePillarScoreUrgency::Interactive => cairn_i64_div(
            ng.wrapping_mul(4i64)
                .wrapping_add(gw.wrapping_mul(5i64))
                .wrapping_add(ge.wrapping_mul(3i64)),
            4i64,
        ),
        SpawnThreePillarScoreUrgency::Async => cairn_i64_div(
            ng.wrapping_mul(4i64)
                .wrapping_add(gw.wrapping_mul(4i64))
                .wrapping_add(ge.wrapping_mul(2i64)),
            4i64,
        ),
    }
}

pub fn spawn_three_pillar_score_performance_score(
    has_samples: bool,
    diff: SpawnThreePillarScoreDifficulty,
    urgency: SpawnThreePillarScoreUrgency,
    non_gate_secs: i64,
    gate_wait_secs: i64,
    gate_exec_secs: i64,
) -> i64 {
    if !has_samples {
        return 0i64;
    }
    let eff = spawn_three_pillar_score_effective_latency_secs(
        urgency,
        non_gate_secs,
        gate_wait_secs,
        gate_exec_secs,
    );
    let t = spawn_three_pillar_score_comfort_secs(diff, urgency);
    if eff <= t {
        return 100i64;
    }
    let h = spawn_three_pillar_score_half_scale_secs(diff, urgency);
    let excess = eff.wrapping_sub(t);
    let scale = h.wrapping_mul(100i64);
    if excess > scale {
        return 0i64;
    }
    cairn_i64_div(scale, h.wrapping_add(excess))
}

pub fn spawn_three_pillar_score_stability_score(
    infra_bps: i64,
    unhealthy_nodes: i64,
    strikes: i64,
    drifted_presets: i64,
    incidents_24h: i64,
) -> i64 {
    let infra_pen = if infra_bps > 0i64 {
        let raw_infra = cairn_i64_div(infra_bps, 50i64);
        if raw_infra >= 100i64 {
            100i64
        } else {
            raw_infra
        }
    } else {
        0i64
    };
    let node_pen = if unhealthy_nodes >= 10i64 {
        100i64
    } else if unhealthy_nodes > 0i64 {
        unhealthy_nodes.wrapping_mul(10i64)
    } else {
        0i64
    };
    let strike_pen = if strikes >= 20i64 {
        100i64
    } else if strikes > 0i64 {
        strikes.wrapping_mul(5i64)
    } else {
        0i64
    };
    let drift_pen = if drifted_presets >= 20i64 {
        100i64
    } else if drifted_presets > 0i64 {
        drifted_presets.wrapping_mul(5i64)
    } else {
        0i64
    };
    let inc_pen = if incidents_24h >= 3i64 { 10i64 } else { 0i64 };
    let pen = infra_pen
        .wrapping_add(node_pen)
        .wrapping_add(strike_pen)
        .wrapping_add(drift_pen)
        .wrapping_add(inc_pen);
    if pen >= 100i64 {
        return 0i64;
    }
    100i64.wrapping_sub(pen)
}

pub fn spawn_three_pillar_score_clamp_tenths(raw: i64) -> i64 {
    if raw <= 0i64 {
        return 0i64;
    }
    if raw >= 1000i64 {
        return 1000i64;
    }
    raw
}

pub fn spawn_three_pillar_score_resource_score(
    goodput_pct: i64,
    l3_overspend_pct: i64,
    has_cpu: bool,
    cpu_tenths: i64,
    has_mem: bool,
    mem_tenths: i64,
    expiring_buckets: i64,
) -> i64 {
    let gp = spawn_three_pillar_score_clamp_score(goodput_pct);
    let l3 = spawn_three_pillar_score_clamp_score(l3_overspend_pct);
    let mut ws = gp
        .wrapping_mul(40i64)
        .wrapping_add(100i64.wrapping_sub(l3).wrapping_mul(20i64));
    let mut wd = 60i64;
    if has_cpu {
        let ct = spawn_three_pillar_score_clamp_tenths(cpu_tenths);
        ws = ws.wrapping_add(1000i64.wrapping_sub(ct).wrapping_mul(2i64));
        wd = wd.wrapping_add(20i64);
    }
    if has_mem {
        let mt = spawn_three_pillar_score_clamp_tenths(mem_tenths);
        ws = ws.wrapping_add(1000i64.wrapping_sub(mt).wrapping_mul(2i64));
        wd = wd.wrapping_add(20i64);
    }
    let base = cairn_i64_div(ws.wrapping_add(cairn_i64_div(wd, 2i64)), wd);
    let exp_pen = if expiring_buckets >= 20i64 {
        100i64
    } else if expiring_buckets > 0i64 {
        expiring_buckets.wrapping_mul(5i64)
    } else {
        0i64
    };
    if exp_pen >= base {
        return 0i64;
    }
    base.wrapping_sub(exp_pen)
}

pub fn spawn_three_pillar_score_weakest_pillar(
    perf_score: i64,
    stab_score: i64,
    res_score: i64,
) -> SpawnThreePillarScorePillarId {
    let p = spawn_three_pillar_score_clamp_score(perf_score);
    let s = spawn_three_pillar_score_clamp_score(stab_score);
    let r = spawn_three_pillar_score_clamp_score(res_score);
    let mut best = p;
    let mut out_id = SpawnThreePillarScorePillarId::Performance;
    if s < best {
        best = s;
        out_id = SpawnThreePillarScorePillarId::Stability;
    }
    if r < best {
        out_id = SpawnThreePillarScorePillarId::Resource;
    }
    out_id
}

pub fn spawn_three_pillar_score_select_rsi_mode(
    perf_score: i64,
    stab_score: i64,
    res_score: i64,
    has_high_diag: bool,
) -> SpawnThreePillarScoreRsiMode {
    let p = spawn_three_pillar_score_clamp_score(perf_score);
    let s = spawn_three_pillar_score_clamp_score(stab_score);
    let r = spawn_three_pillar_score_clamp_score(res_score);
    if has_high_diag || p < 80i64 || s < 80i64 || r < 80i64 {
        return SpawnThreePillarScoreRsiMode::FloorRaising;
    }
    SpawnThreePillarScoreRsiMode::CeilingRaising
}

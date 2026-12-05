#![cfg(test)]

//! The coordination DAG's adversarial tests: closed-type invariants (`adt_invariants`),
//! causal-chain refusal (`causal_chain_adversarial`), gate evidence (`gate_adversarial`),
//! lease algebra (`lease_adversarial`), node lifecycle (`lifecycle_adversarial`),
//! rollup digests (`rollup_adversarial`), scale stress (`scale_stress`),
//! topology (`topology_adversarial`), wave planning (`wave_adversarial`),
//! and wire fuzzing (`wire_fuzz`).

mod adt_invariants;
mod causal_chain_adversarial;
mod gate_adversarial;
mod lease_adversarial;
mod lifecycle_adversarial;
mod rollup_adversarial;
mod scale_stress;
mod topology_adversarial;
mod wave_adversarial;
mod wire_fuzz;

#![cfg(test)]

//! The coordination kernel's tests: the golden `spawn-context-v1` vectors
//! (`golden`) and strict-parse refusals (`wire`), the bounded values
//! (`values`), the lease algebra's laws (`lease`) and the exhaustive drift
//! truth table (`classify`). `samples` builds the records the golden vectors
//! encode.

mod classify;
mod golden;
mod lease;
mod samples;
mod values;
mod wire;

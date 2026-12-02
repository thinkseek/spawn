# Observer & Jev Offline Golden Replay Suite

`evals/observer/golden_cases.json` holds curated deterministic (Tier 1) and
ambiguous model-replay (Tier 2) snapshots evaluated offline by `spawn-eval`
against `spawn_core::observe` and `spawn_jev`.

## Coverage

- **All 5 semantic states**: `WORKING`, `WAITING`, `BLOCKED`, `COMPLETED`, `UNKNOWN`
- **Tier-1 rules invariants**: `NeverRan`, `EndStalled`, `permission_pending`,
  screen `Permission`, fresh `Busy` screens, `perpetual` supervisor exits,
  and `WaitingForBackgroundJob` (`open_jobs > 0` taking precedence over
  `at_prompt` and `QUIET_AFTER`).
- **Tier-2 Jev contract & narrowing**: `TurnStoppedIdle`, `QuietLive` (including
  hung `open_tools >= LONG_TOOL` overriding `Busy` spinner redraws),
  `EngineError`, `ExitedOnItsOwn` (zero and non-zero exits), `Lost`,
  `perpetual` `COMPLETED -> WAITING` probability folding, `risky` and
  `disagreement` attention triggers, probabilities-only replies, trailing
  `HUMAN:` overrides, and `SemanticState::ALL` criteria wire ordering in
  `spawn_jev::build_request`.

## Running

```bash
cargo run --offline -p spawn-eval
cargo test --offline -p spawn-eval
```

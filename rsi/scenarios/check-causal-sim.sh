#!/bin/sh
# Check (#382 Part 2): spawn-sim is the deterministic cross-loop
# causal-invariant chaos simulator for docs/design.md §14.
#
# This gate runs two things in one binary invocation:
#   1. a clean 200-seed x 300-step sweep with ZERO invariant violations
#      (the five §14 invariants are derived from the event log, the command
#      queue, the parent-pointer commit DAG and the live producer registry);
#   2. all six injected bug shapes, each of which must be detected and raise
#      exactly its required InvariantId mapping:
#        CountFailedStopAsDone      -> IntentIsNotOutcome
#        GateWithoutCheckpointSeq   -> NoCrossLoopOrderingAssumption
#        TreatMissingObservationAsIdle -> AbsenceIsNotState
#        SkipCasMainCheck           -> LatestStateIsNotEvidence
#        DropLandedRecovery         -> LatestStateIsNotEvidence
#        WaitOnRetiredAutoMerge     -> NoDeadProducerWait
#
# The binary exits non-zero (1) on any clean-sweep violation, missed bug or
# mapping mismatch, and (2) on usage/serialization errors.
set -eu

cargo run --offline --locked --quiet -p spawn-sim -- \
    --seeds 200 \
    --steps 300 \
    --verify-bug-detection

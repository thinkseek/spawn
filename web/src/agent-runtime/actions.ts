// Latest-screen guards for terminal actions.
import type { SessionRole } from "../token.ts";
import {
  evaluateActionCapabilities,
  withStaleGuard,
  type ActionCapabilities,
} from "./snapshot.ts";
import type { TuiSnapshot } from "./types.ts";

export interface LatestSnapshot {
  address: string;
  snapshot: TuiSnapshot;
  seq: number;
}

export const isStaleSnapshotFetch = (
  held: LatestSnapshot | null,
  address: string,
  seq: number,
): boolean => held !== null && held.address === address && held.seq > seq;

export const snapshotPredatesAction = (held: LatestSnapshot, answeredSeq: number): boolean =>
  held.seq <= answeredSeq;

/** Only a refreshSeq bump on the same address bypasses ETag; switching terminals starts fresh. */
export function snapshotRefreshBypass(
  previous: { address: string | null; refreshSeq: number },
  next: { address: string | null; refreshSeq: number },
): boolean {
  return previous.address === next.address && next.refreshSeq > previous.refreshSeq;
}

export function capabilitiesOfLatestSnapshot(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  latest: LatestSnapshot | null,
  address: string,
  answeredSeq: number,
): ActionCapabilities {
  const held = latest?.address === address ? latest : null;
  const capabilities = evaluateActionCapabilities(
    role,
    serverReadOnlyRefused,
    held ? { kind: "ready", address, snapshot: held.snapshot, capturedAtMs: 0 } : { kind: "idle" },
    address,
  );
  return held && snapshotPredatesAction(held, answeredSeq)
    ? withStaleGuard(capabilities)
    : capabilities;
}

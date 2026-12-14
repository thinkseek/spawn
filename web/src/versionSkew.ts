// Version skew and last self-upgrade decision helpers (#623).
import { readStoredJson, writeStoredJson, type KeyValueStore } from "./browserStorage.ts";

export type UpgradeLifecycle =
  | { kind: "pending"; update_id: string; from_version: string; to_version: string }
  | { kind: "trial_prepared"; update_id: string; from_version: string; to_version: string }
  | { kind: "committed"; update_id: string; version: string; at_ms: number }
  | {
      kind: "rolled_back";
      update_id: string;
      restored_version: string;
      failed_version: string;
      reason: string;
      at_ms: number;
    }
  | {
      kind: "rollback_failed";
      update_id: string;
      failed_version: string;
      reason: string;
      at_ms: number;
    };

export type NodeRolloutStatus =
  | { readonly state: "current"; readonly tag: string }
  | { readonly state: "upgrading"; readonly tag: string | null }
  | { readonly state: "rolled_back"; readonly tag: string }
  | { readonly state: "behind"; readonly tag: string };

export interface HomeNodeBuild {
  name: string;
  build_sha: string;
  node_version?: string | null;
  rollout?: NodeRolloutStatus | null;
}
export interface HomeUpgrade {
  server_build_sha: string | null;
  nodes: HomeNodeBuild[];
  last: UpgradeLifecycle | null;
}
export interface BehindNode {
  readonly name: string;
  readonly sha: string;
  readonly version: string | null;
  readonly targetTag: string;
  readonly rolloutState: "behind" | "rolled_back";
}
export interface DivergedNode {
  readonly name: string;
  readonly sha: string;
  readonly version: string | null;
}
export type VersionSkewStatus =
  | { readonly kind: "aligned" }
  | {
      readonly kind: "skewed";
      readonly clientSha: string;
      readonly serverSha: string;
      readonly behindNodes: readonly BehindNode[];
      readonly divergedNodes: readonly DivergedNode[];
    };

const SHA = /^[0-9a-f]{7,64}$/;

export function sameBuild(left: string, right: string): boolean | null {
  const a = left.trim().toLowerCase();
  const b = right.trim().toLowerCase();
  return SHA.test(a) && SHA.test(b) ? a.startsWith(b) || b.startsWith(a) : null;
}

const nodeVersion = (node: HomeNodeBuild): string | null => node.node_version?.trim() || null;

export function versionSkew(clientSha: string, upgrade: HomeUpgrade | null): VersionSkewStatus {
  if (!upgrade) return { kind: "aligned" };
  const serverSha = upgrade.server_build_sha?.trim() ?? "";
  const client = clientSha.trim();
  const clientBehind = serverSha !== "" && sameBuild(client, serverSha) === false;
  const behindNodes: BehindNode[] = [];
  const divergedNodes: DivergedNode[] = [];

  if (upgrade.nodes.some((n) => n.rollout != null)) {
    for (const node of upgrade.nodes) {
      const r = node.rollout;
      if (r && (r.state === "behind" || r.state === "rolled_back")) {
        behindNodes.push({
          name: node.name,
          sha: node.build_sha,
          version: nodeVersion(node),
          targetTag: r.tag,
          rolloutState: r.state,
        });
      }
    }
  } else {
    const valid = upgrade.nodes.filter((n) => sameBuild(n.build_sha, n.build_sha) === true);
    const clusters: string[] = [];
    for (const n of [...valid].sort((a, b) => b.build_sha.trim().length - a.build_sha.trim().length))
      if (!clusters.some((rep) => sameBuild(n.build_sha, rep) === true)) clusters.push(n.build_sha);
    if (clusters.length >= 2) {
      for (const n of valid)
        divergedNodes.push({ name: n.name, sha: n.build_sha, version: nodeVersion(n) });
    }
  }

  return !clientBehind && behindNodes.length === 0 && divergedNodes.length === 0
    ? { kind: "aligned" }
    : { kind: "skewed", clientSha: clientBehind ? client : "", serverSha, behindNodes, divergedNodes };
}

export const COMMITTED_NOTICE_MS = 24 * 60 * 60 * 1000;

export const upgradeNoticeKey = (last: UpgradeLifecycle): string =>
  `upgrade:${last.update_id}:${last.kind}`;

export const skewNoticeKey = (skew: Extract<VersionSkewStatus, { kind: "skewed" }>): string =>
  `skew:${skew.clientSha}:${skew.serverSha}:${skew.behindNodes
    .map((n) => `${n.name}@${n.sha}->${n.targetTag}:${n.rolloutState}`)
    .join(",")}:${skew.divergedNodes.map((n) => `${n.name}@${n.sha}`).join(",")}`;

export const upgradeNotice = (
  last: UpgradeLifecycle | null,
  nowMs: number,
  dismissed: ReadonlySet<string>,
): UpgradeLifecycle | null =>
  last === null ||
  dismissed.has(upgradeNoticeKey(last)) ||
  (last.kind === "committed" && nowMs - last.at_ms > COMMITTED_NOTICE_MS)
    ? null
    : last;

export interface UpgradeImpact {
  runningAgents: number;
  inFlightTasks: number;
  nodes: string[];
}

export const upgradeImpact = (home: {
  agents: { running: number };
  missions: { tasks: { in_flight: number } };
  cluster: { nodes: ReadonlyArray<{ name: string }> };
}): UpgradeImpact => ({
  runningAgents: home.agents.running,
  inFlightTasks: home.missions.tasks.in_flight,
  nodes: home.cluster.nodes.map((n) => n.name),
});

export const DISMISSED_STORAGE_KEY = "spawn.home.dismissedNotices";
const DISMISSED_KEEP = 32;

export function readDismissed(store: KeyValueStore | null): Set<string> {
  const raw = readStoredJson(store, DISMISSED_STORAGE_KEY, []);
  return new Set(Array.isArray(raw) ? raw.filter((k): k is string => typeof k === "string") : []);
}

export function writeDismissed(store: KeyValueStore | null, key: string): Set<string> {
  const next = [...readDismissed(store)].filter((k) => k !== key).concat(key).slice(-DISMISSED_KEEP);
  writeStoredJson(store, DISMISSED_STORAGE_KEY, next);
  return new Set(next);
}

// Version skew and the last self-upgrade, as Home tells them (#623).
//
// Pure (no DOM, no fetch): `node --test web/test/versionSkew.test.ts` loads
// it as it is. The server says its own build, each worker's, and the last
// upgrade by its `update_id` (`GET /api/home` `upgrade`,
// crates/spawn-cli/src/serve/home/upgrade.rs); this module decides what the
// page shows and which notice the owner has closed, one event at a time.

/** One self-upgrade by its `update_id` (`upgrade-state.json`, #623;
 *  crates/spawn-cli/src/serve/home/upgrade.rs). */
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
  | { kind: "rollback_failed"; update_id: string; failed_version: string; reason: string; at_ms: number };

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
      /** "" when this bundle matches or does not know its build. */
      readonly clientSha: string;
      /** "" when server_build_sha is absent (node-only skew). */
      readonly serverSha: string;
      readonly behindNodes: readonly BehindNode[];
      readonly divergedNodes: readonly DivergedNode[];
    };

const SHA = /^[0-9a-f]{7,64}$/;

/** Two build stamps name one build when one is a prefix of the other (a
 *  12-character stamp and the full commit, say). Anything that is not a
 *  lowercase hex SHA of 7+ characters is unknown, never a skew. */
export function sameBuild(left: string, right: string): boolean | null {
  const a = left.trim().toLowerCase();
  const b = right.trim().toLowerCase();
  if (!SHA.test(a) || !SHA.test(b)) return null;
  return a.startsWith(b) || b.startsWith(a);
}

function nodeVersion(node: HomeNodeBuild): string | null {
  const trimmed = node.node_version?.trim() ?? "";
  return trimmed !== "" ? trimmed : null;
}

/** The skew between this bundle and the control plane (`thinkseek/spawn`),
 *  plus worker-node skew (`thinkseek/spawn-node`) from each node's rollout
 *  verdict or fleet build divergence. Node SHAs are never compared against
 *  `server_build_sha` because `spawn` and `spawn-node` are separate repos. */
export function versionSkew(clientSha: string, upgrade: HomeUpgrade | null): VersionSkewStatus {
  if (upgrade === null) return { kind: "aligned" };
  const serverSha = upgrade.server_build_sha?.trim() ?? "";
  const client = clientSha.trim();
  const clientBehind = serverSha !== "" && sameBuild(client, serverSha) === false;

  const hasRollout = upgrade.nodes.some((node) => node.rollout !== null && node.rollout !== undefined);
  const behindNodes: BehindNode[] = [];
  const divergedNodes: DivergedNode[] = [];

  if (hasRollout) {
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
    const validNodes = upgrade.nodes.filter((node) => sameBuild(node.build_sha, node.build_sha) === true);
    const byLength = [...validNodes].sort((a, b) => b.build_sha.trim().length - a.build_sha.trim().length);
    const clusters: string[] = [];
    for (const node of byLength) {
      if (!clusters.some((rep) => sameBuild(node.build_sha, rep) === true)) {
        clusters.push(node.build_sha);
      }
    }
    if (clusters.length >= 2) {
      for (const node of validNodes) {
        divergedNodes.push({
          name: node.name,
          sha: node.build_sha,
          version: nodeVersion(node),
        });
      }
    }
  }

  if (!clientBehind && behindNodes.length === 0 && divergedNodes.length === 0) {
    return { kind: "aligned" };
  }
  return {
    kind: "skewed",
    clientSha: clientBehind ? client : "",
    serverSha,
    behindNodes,
    divergedNodes,
  };
}

/** A committed upgrade is news for this long; a failed one until closed. */
export const COMMITTED_NOTICE_MS = 24 * 60 * 60 * 1000;

/** One key per event: closing the pending notice of an update never hides
 *  its outcome, and closing one skew never hides the next. */
export function upgradeNoticeKey(last: UpgradeLifecycle): string {
  return `upgrade:${last.update_id}:${last.kind}`;
}

export function skewNoticeKey(skew: Extract<VersionSkewStatus, { kind: "skewed" }>): string {
  const behind = skew.behindNodes
    .map((node) => `${node.name}@${node.sha}->${node.targetTag}:${node.rolloutState}`)
    .join(",");
  const diverged = skew.divergedNodes.map((node) => `${node.name}@${node.sha}`).join(",");
  return `skew:${skew.clientSha}:${skew.serverSha}:${behind}:${diverged}`;
}

/** The upgrade to tell the owner of, or null: none recorded, closed, or a
 *  commit older than {@link COMMITTED_NOTICE_MS}. */
export function upgradeNotice(
  last: UpgradeLifecycle | null,
  nowMs: number,
  dismissed: ReadonlySet<string>,
): UpgradeLifecycle | null {
  if (last === null || dismissed.has(upgradeNoticeKey(last))) return null;
  if (last.kind === "committed" && nowMs - last.at_ms > COMMITTED_NOTICE_MS) return null;
  return last;
}

/** What a pending upgrade interrupts: the work under way and the nodes. */
export interface UpgradeImpact {
  runningAgents: number;
  inFlightTasks: number;
  nodes: string[];
}

export function upgradeImpact(home: {
  agents: { running: number };
  missions: { tasks: { in_flight: number } };
  cluster: { nodes: ReadonlyArray<{ name: string }> };
}): UpgradeImpact {
  return {
    runningAgents: home.agents.running,
    inFlightTasks: home.missions.tasks.in_flight,
    nodes: home.cluster.nodes.map((node) => node.name),
  };
}

// The closed notices, kept in the browser (the newest few).

export const DISMISSED_STORAGE_KEY = "spawn.home.dismissedNotices";
const DISMISSED_KEEP = 32;

type KeyValueStore = Pick<Storage, "getItem" | "setItem">;

export function readDismissed(store: KeyValueStore | null): Set<string> {
  try {
    const raw = JSON.parse(store?.getItem(DISMISSED_STORAGE_KEY) ?? "[]") as unknown;
    return new Set(Array.isArray(raw) ? raw.filter((key): key is string => typeof key === "string") : []);
  } catch {
    return new Set();
  }
}

export function writeDismissed(store: KeyValueStore | null, key: string): Set<string> {
  const keys = [...readDismissed(store)].filter((kept) => kept !== key);
  keys.push(key);
  const next = keys.slice(-DISMISSED_KEEP);
  try {
    store?.setItem(DISMISSED_STORAGE_KEY, JSON.stringify(next));
  } catch {
    // Storage full or blocked: the notice stays closed for this page only.
  }
  return new Set(next);
}

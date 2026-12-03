// File and relation indexes, graph validation, and deterministic mission
// sort/topic helpers.

import { RELATION_KINDS, type Feature, type FeatureState, type RelationKind } from "../features.ts";
import {
  type FileIndex,
  type GraphValidationIssue,
  type IncomingRelation,
  type OutgoingRelation,
  type RelationIndex,
} from "./types.ts";

export function emptyStateCounts(): Record<FeatureState, number> {
  return { planned: 0, implemented: 0, verified: 0, live: 0 };
}

export function firstLine(text: string): string {
  const line = text.split(/\r?\n/, 1)[0]?.trim() ?? "";
  return line.length > 96 ? `${line.slice(0, 95)}…` : line;
}

/** Build a bidirectional index of repo files -> owning features. */
export function buildFileIndex(features: Feature[]): FileIndex {
  const fileToFeatures: Record<string, Feature[]> = {};
  const sortedFeatures = [...features].sort((a, b) => a.id.localeCompare(b.id));
  for (const feature of sortedFeatures) {
    const seenForFeature = new Set<string>();
    for (const file of feature.files) {
      if (!file || seenForFeature.has(file)) continue;
      seenForFeature.add(file);
      if (!fileToFeatures[file]) {
        fileToFeatures[file] = [];
      }
      fileToFeatures[file].push(feature);
    }
  }
  const allFiles = Object.keys(fileToFeatures).sort((a, b) => a.localeCompare(b));
  const sharedFiles: Record<string, Feature[]> = {};
  for (const file of allFiles) {
    if (fileToFeatures[file].length > 1) {
      sharedFiles[file] = fileToFeatures[file];
    }
  }
  return { fileToFeatures, sharedFiles, allFiles };
}

/** Co-owning features of a file, excluding the currently inspected feature. */
export function getSharedCoOwners(
  index: FileIndex,
  filePath: string,
  excludeFeatureId: string,
): Feature[] {
  const owners = index.fileToFeatures[filePath];
  if (!owners || owners.length <= 1) return [];
  return owners.filter((owner) => owner.id !== excludeFeatureId);
}

/** Build outgoing & incoming typed-relation lookup maps. */
export function buildRelationIndex(features: Feature[]): RelationIndex {
  const byId = new Map<string, Feature>(features.map((f) => [f.id, f]));
  const outgoing: Record<string, OutgoingRelation[]> = {};
  const incoming: Record<string, IncomingRelation[]> = {};
  const countsByKind = Object.fromEntries(
    RELATION_KINDS.map((kind) => [kind, 0]),
  ) as Record<RelationKind, number>;

  let total = 0;
  for (const feature of features) {
    outgoing[feature.id] = [];
    if (!incoming[feature.id]) incoming[feature.id] = [];
  }

  for (const feature of features) {
    for (const rel of feature.relations) {
      const targetFeature = byId.get(rel.target) ?? null;
      outgoing[feature.id].push({
        kind: rel.kind,
        target: rel.target,
        label: rel.label,
        targetFeature,
      });
      if (!incoming[rel.target]) incoming[rel.target] = [];
      incoming[rel.target].push({
        kind: rel.kind,
        source: feature.id,
        label: rel.label,
        sourceFeature: feature,
      });
      countsByKind[rel.kind] += 1;
      total += 1;
    }
  }

  return { outgoing, incoming, countsByKind, total };
}

/** Validate explicit feature links and hierarchy, detecting self-links,
 * dangling targets, and cycles in `parent`, `depends_on`, and `contains`. */
export function validateFeatureGraph(features: Feature[]): GraphValidationIssue[] {
  const issues: GraphValidationIssue[] = [];
  const ids = new Set(features.map((f) => f.id));

  const parentEdges = new Map<string, string[]>();
  const dependsEdges = new Map<string, string[]>();
  const containsEdges = new Map<string, string[]>();

  for (const feature of features) {
    if (feature.parent !== null) {
      if (feature.parent === feature.id) {
        issues.push({
          kind: "self_link",
          featureId: feature.id,
          targetId: feature.parent,
          message: `Feature \`${feature.id}\` cannot be its own parent`,
        });
      } else if (!ids.has(feature.parent)) {
        issues.push({
          kind: "dangling_parent",
          featureId: feature.id,
          targetId: feature.parent,
          message: `Feature \`${feature.id}\` references missing parent \`${feature.parent}\``,
        });
      } else {
        parentEdges.set(feature.id, [feature.parent]);
      }
    }

    for (const rel of feature.relations) {
      if (rel.target === feature.id) {
        issues.push({
          kind: "self_link",
          featureId: feature.id,
          targetId: rel.target,
          relationKind: rel.kind,
          message: `Feature \`${feature.id}\` cannot link \`${rel.kind}\` to itself`,
        });
      } else if (!ids.has(rel.target)) {
        issues.push({
          kind: "dangling_relation",
          featureId: feature.id,
          targetId: rel.target,
          relationKind: rel.kind,
          message: `Feature \`${feature.id}\` relation \`${rel.kind}\` references missing target \`${rel.target}\``,
        });
      } else if (rel.kind === "depends_on") {
        const list = dependsEdges.get(feature.id) ?? [];
        list.push(rel.target);
        dependsEdges.set(feature.id, list);
      } else if (rel.kind === "contains") {
        const list = containsEdges.get(feature.id) ?? [];
        list.push(rel.target);
        containsEdges.set(feature.id, list);
      }
    }
  }

  for (const cycle of findCycles(parentEdges)) {
    issues.push({
      kind: "parent_cycle",
      featureId: cycle[0],
      cycle,
      message: `Parent hierarchy cycle: ${cycle.join(" -> ")}`,
    });
  }
  for (const cycle of findCycles(dependsEdges)) {
    issues.push({
      kind: "depends_on_cycle",
      featureId: cycle[0],
      cycle,
      message: `depends_on cycle: ${cycle.join(" -> ")}`,
    });
  }
  for (const cycle of findCycles(containsEdges)) {
    issues.push({
      kind: "contains_cycle",
      featureId: cycle[0],
      cycle,
      message: `contains cycle: ${cycle.join(" -> ")}`,
    });
  }

  return issues;
}

function findCycles(edges: Map<string, string[]>): string[][] {
  const state = new Map<string, 1 | 2>(); // 1 = visiting, 2 = visited
  const stack: string[] = [];
  const cycles: string[][] = [];
  const reported = new Set<string>();

  function dfs(node: string): void {
    state.set(node, 1);
    stack.push(node);
    for (const next of edges.get(node) ?? []) {
      const nextState = state.get(next);
      if (nextState === 1) {
        const start = stack.indexOf(next);
        const cycle = [...stack.slice(start), next];
        const canonical = [...cycle.slice(0, -1)].sort().join("|");
        if (!reported.has(canonical)) {
          reported.add(canonical);
          cycles.push(cycle);
        }
      } else if (nextState === undefined) {
        dfs(next);
      }
    }
    stack.pop();
    state.set(node, 2);
  }

  for (const node of [...edges.keys()].sort()) {
    if (state.get(node) === undefined) {
      dfs(node);
    }
  }
  return cycles;
}

const DOMAIN_KEYWORDS: Array<{ key: string; label: string; pattern: RegExp }> = [
  {
    key: "serve-api",
    label: "Serve & API",
    pattern: /\b(serve|api|http|endpoint|route|etag|sse|poll|server|auth|token)\b/i,
  },
  {
    key: "web-ui",
    label: "Web UI & Views",
    pattern: /\b(web|ui|view|page|dashboard|sidebar|card|chart|timeline|mind.?map|drawer|theme|css|frontend)\b/i,
  },
  {
    key: "gate-verify",
    label: "Gate & Verification",
    pattern: /\b(gate|verify|verification|scenario|check|test|audit|lint|clippy|scorecard|judge)\b/i,
  },
  {
    key: "mission-backlog",
    label: "Mission & Backlog",
    pattern: /\b(mission|backlog|objective|feature.?map|mapping|rsi|roadmap|plan)\b/i,
  },
  {
    key: "agents-sessions",
    label: "Agents & Sessions",
    pattern: /\b(agent|session|worker|resident|task|supervisor|review|handoff|prompt)\b/i,
  },
  {
    key: "storage-postgres",
    label: "Storage & Postgres",
    pattern: /\b(store|postgres|sql|database|db|migration|schema|event|log|record|stream)\b/i,
  },
  {
    key: "deploy-ops",
    label: "Deploy & Runtime",
    pattern: /\b(deploy|ship|release|systemd|service|git|land|landing|branch|worktree|cli)\b/i,
  },
];

export function extractTopic(feature: Feature): { key: string; label: string } | null {
  if (feature.tags.length > 0) {
    const tag = feature.tags[0];
    return {
      key: `tag:${tag}`,
      label: tag.replace(/[-_]+/g, " ").replace(/\b\w/g, (ch) => ch.toUpperCase()),
    };
  }

  const prefixMatch = feature.title.match(/^([A-Za-z][A-Za-z0-9 /_-]{1,26})(?::|\s+—\s+|\s+-\s+)/);
  if (prefixMatch) {
    const raw = prefixMatch[1].trim();
    const key = raw.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
    if (key.length >= 2 && key !== "objective") {
      return {
        key: `prefix:${key}`,
        label: raw.charAt(0).toUpperCase() + raw.slice(1),
      };
    }
  }

  if (feature.files.length > 0) {
    const parts = feature.files[0].split("/");
    if (parts.length >= 2) {
      const dir = `${parts[0]}/${parts[1]}`;
      return { key: `dir:${dir}`, label: dir };
    }
  }

  const text = `${feature.title} ${feature.summary ?? ""}`;
  for (const domain of DOMAIN_KEYWORDS) {
    if (domain.pattern.test(text)) {
      return { key: `domain:${domain.key}`, label: domain.label };
    }
  }

  return null;
}

export function objectiveOrderKey(feature: Feature): number {
  if (feature.objectives.length > 0) {
    return Math.min(...feature.objectives);
  }
  const match = feature.id.match(/(\d+)/);
  return match ? Number(match[1]) : Number.MAX_SAFE_INTEGER;
}

export function sortFeaturesDeterministically(features: Feature[]): Feature[] {
  return [...features].sort((a, b) => {
    const oa = objectiveOrderKey(a);
    const ob = objectiveOrderKey(b);
    if (oa !== ob) return oa - ob;
    return a.title.localeCompare(b.title) || a.id.localeCompare(b.id);
  });
}

export function rangeLabel(missionId: number, slice: Feature[]): string {
  const first = slice[0];
  const last = slice[slice.length - 1];
  const firstObj = first.objectives[0];
  const lastObj = last.objectives[0];
  if (firstObj !== undefined && lastObj !== undefined) {
    const pad = (n: number) => `${missionId}/${String(n).padStart(3, "0")}`;
    return firstObj === lastObj ? `Objective ${pad(firstObj)}` : `Objectives ${pad(firstObj)}–${pad(lastObj)}`;
  }
  const a = (first.title[0] ?? "#").toUpperCase();
  const b = (last.title[0] ?? "#").toUpperCase();
  return a === b ? `Group ${a}` : `Group ${a}–${b}`;
}

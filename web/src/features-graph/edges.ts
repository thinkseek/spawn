import { RELATION_KINDS, type Feature, type FeatureState, type RelationKind } from "../features.ts";
import type {
  FileIndex,
  GraphValidationIssue,
  IncomingRelation,
  OutgoingRelation,
  RelationIndex,
} from "./types.ts";

export const emptyStateCounts = (): Record<FeatureState, number> => ({
  planned: 0,
  implemented: 0,
  verified: 0,
  live: 0,
});

function ownList<T>(map: Record<string, T[]>, key: string): T[] {
  if (!Object.hasOwn(map, key)) Object.defineProperty(map, key, { value: [], enumerable: true, configurable: true, writable: true });
  return map[key];
}

export function firstLine(text: string): string {
  const line = text.split(/\r?\n/, 1)[0]?.trim() ?? "";
  return line.length > 96 ? `${line.slice(0, 95)}…` : line;
}

export function buildFileIndex(features: Feature[]): FileIndex {
  const fileToFeatures: Record<string, Feature[]> = {};
  for (const f of [...features].sort((a, b) => a.id.localeCompare(b.id))) {
    for (const file of new Set(f.files)) {
      if (!file) continue;
      ownList(fileToFeatures, file).push(f);
    }
  }
  const allFiles = Object.keys(fileToFeatures).sort((a, b) => a.localeCompare(b));
  const sharedFiles: Record<string, Feature[]> = {};
  for (const file of allFiles)
    if (fileToFeatures[file].length > 1) Object.defineProperty(sharedFiles, file, { value: fileToFeatures[file], enumerable: true, configurable: true, writable: true });
  return { fileToFeatures, sharedFiles, allFiles };
}

export function getSharedCoOwners(
  index: FileIndex,
  filePath: string,
  excludeFeatureId: string,
): Feature[] {
  const owners = Object.hasOwn(index.fileToFeatures, filePath) ? index.fileToFeatures[filePath] : undefined;
  return !owners || owners.length <= 1 ? [] : owners.filter((o) => o.id !== excludeFeatureId);
}

export function buildRelationIndex(features: Feature[]): RelationIndex {
  const byId = new Map(features.map((f) => [f.id, f]));
  const outgoing: Record<string, OutgoingRelation[]> = {};
  const incoming: Record<string, IncomingRelation[]> = {};
  const countsByKind = Object.fromEntries(RELATION_KINDS.map((k) => [k, 0])) as Record<
    RelationKind,
    number
  >;
  let total = 0;
  for (const f of features) {
    Object.defineProperty(outgoing, f.id, { value: [], enumerable: true, configurable: true, writable: true });
    ownList(incoming, f.id);
  }
  for (const f of features) {
    for (const r of f.relations) {
      outgoing[f.id].push({
        kind: r.kind,
        target: r.target,
        label: r.label,
        targetFeature: byId.get(r.target) ?? null,
      });
      ownList(incoming, r.target).push({
        kind: r.kind,
        source: f.id,
        label: r.label,
        sourceFeature: f,
      });
      if (Object.hasOwn(countsByKind, r.kind)) countsByKind[r.kind] += 1;
      total += 1;
    }
  }
  return { outgoing, incoming, countsByKind, total };
}

function findCycles(edges: Map<string, string[]>): string[][] {
  const state = new Map<string, 1 | 2>();
  const stack: string[] = [];
  const cycles: string[][] = [];
  const reported = new Set<string>();
  const dfs = (node: string) => {
    state.set(node, 1);
    stack.push(node);
    for (const next of edges.get(node) ?? []) {
      const s = state.get(next);
      if (s === 1) {
        const cycle = [...stack.slice(stack.indexOf(next)), next];
        const canon = [...cycle.slice(0, -1)].sort().join("|");
        if (!reported.has(canon)) {
          reported.add(canon);
          cycles.push(cycle);
        }
      } else if (s === undefined) {
        dfs(next);
      }
    }
    stack.pop();
    state.set(node, 2);
  };
  for (const n of [...edges.keys()].sort()) if (state.get(n) === undefined) dfs(n);
  return cycles;
}

export function validateFeatureGraph(features: Feature[]): GraphValidationIssue[] {
  const issues: GraphValidationIssue[] = [];
  const ids = new Set(features.map((f) => f.id));
  const parentEdges = new Map<string, string[]>();
  const dependsEdges = new Map<string, string[]>();
  const containsEdges = new Map<string, string[]>();

  for (const f of features) {
    if (f.parent !== null) {
      if (f.parent === f.id) {
        issues.push({
          kind: "self_link",
          featureId: f.id,
          targetId: f.parent,
          message: `Feature \`${f.id}\` cannot be its own parent`,
        });
      } else if (!ids.has(f.parent)) {
        issues.push({
          kind: "dangling_parent",
          featureId: f.id,
          targetId: f.parent,
          message: `Feature \`${f.id}\` references missing parent \`${f.parent}\``,
        });
      } else {
        parentEdges.set(f.id, [f.parent]);
      }
    }
    for (const r of f.relations) {
      if (r.target === f.id) {
        issues.push({
          kind: "self_link",
          featureId: f.id,
          targetId: r.target,
          relationKind: r.kind,
          message: `Feature \`${f.id}\` cannot link \`${r.kind}\` to itself`,
        });
      } else if (!ids.has(r.target)) {
        issues.push({
          kind: "dangling_relation",
          featureId: f.id,
          targetId: r.target,
          relationKind: r.kind,
          message: `Feature \`${f.id}\` relation \`${r.kind}\` references missing target \`${r.target}\``,
        });
      } else if (r.kind === "depends_on" || r.kind === "contains") {
        const map = r.kind === "depends_on" ? dependsEdges : containsEdges;
        const arr = map.get(f.id) ?? [];
        arr.push(r.target);
        map.set(f.id, arr);
      }
    }
  }

  for (const [edges, kind, label] of [
    [parentEdges, "parent_cycle", "Parent hierarchy cycle"],
    [dependsEdges, "depends_on_cycle", "depends_on cycle"],
    [containsEdges, "contains_cycle", "contains cycle"],
  ] as const) {
    for (const cycle of findCycles(edges)) {
      issues.push({ kind, featureId: cycle[0], cycle, message: `${label}: ${cycle.join(" -> ")}` });
    }
  }
  return issues;
}

const DOMAIN_KEYWORDS: ReadonlyArray<{ key: string; label: string; pattern: RegExp }> = [
  {
    key: "serve-api",
    label: "Serve & API",
    pattern: /\b(serve|api|http|endpoint|route|etag|sse|poll|server|auth|token)\b/i,
  },
  {
    key: "web-ui",
    label: "Web UI & Views",
    pattern:
      /\b(web|ui|view|page|dashboard|sidebar|card|chart|timeline|mind.?map|drawer|theme|css|frontend)\b/i,
  },
  {
    key: "gate-verify",
    label: "Gate & Verification",
    pattern:
      /\b(gate|verify|verification|scenario|check|test|audit|lint|clippy|scorecard|judge)\b/i,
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
      label: tag.replace(/[-_]+/g, " ").replace(/\b\w/g, (c) => c.toUpperCase()),
    };
  }
  const m = feature.title.match(/^([A-Za-z][A-Za-z0-9 /_-]{1,26})(?::|\s+—\s+|\s+-\s+)/);
  if (m) {
    const raw = m[1].trim();
    const key = raw
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-|-$/g, "");
    if (key.length >= 2 && key !== "objective")
      return { key: `prefix:${key}`, label: raw.charAt(0).toUpperCase() + raw.slice(1) };
  }
  if (feature.files.length > 0) {
    const parts = feature.files[0].split("/");
    if (parts.length >= 2)
      return { key: `dir:${parts[0]}/${parts[1]}`, label: `${parts[0]}/${parts[1]}` };
  }
  const text = `${feature.title} ${feature.summary ?? ""}`;
  for (const d of DOMAIN_KEYWORDS)
    if (d.pattern.test(text)) return { key: `domain:${d.key}`, label: d.label };
  return null;
}

export function objectiveOrderKey(feature: Feature): number {
  if (feature.objectives.length > 0) return Math.min(...feature.objectives);
  const m = feature.id.match(/(\d+)/);
  return m ? Number(m[1]) : Number.MAX_SAFE_INTEGER;
}

export const sortFeaturesDeterministically = (features: Feature[]): Feature[] =>
  [...features].sort(
    (a, b) =>
      objectiveOrderKey(a) - objectiveOrderKey(b) ||
      a.title.localeCompare(b.title) ||
      a.id.localeCompare(b.id),
  );

export function rangeLabel(missionId: number, slice: Feature[]): string {
  const first = slice[0];
  const last = slice[slice.length - 1];
  const fo = first.objectives[0];
  const lo = last.objectives[0];
  if (fo !== undefined && lo !== undefined) {
    const pad = (n: number) => `${missionId}/${String(n).padStart(3, "0")}`;
    return fo === lo ? `Objective ${pad(fo)}` : `Objectives ${pad(fo)}–${pad(lo)}`;
  }
  const a = (first.title[0] ?? "#").toUpperCase();
  const b = (last.title[0] ?? "#").toUpperCase();
  return a === b ? `Group ${a}` : `Group ${a}–${b}`;
}

import {
  emptySingleTruthCounts,
  type Feature,
  type FeatureMission,
  type FeatureState,
  type SingleTruthCounts,
} from "./features.ts";
import { buildFeatureMindMapTree, type RelationIndex } from "./featuresGraph.ts";

export type ArchitectureLayerId =
  | "interface"
  | "control"
  | "observation"
  | "ledger"
  | "execution"
  | "foundation";
export type EntityRelationRole = "focused" | "upstream" | "downstream" | "neutral";

interface EntityCopy {
  id: string;
  layer: ArchitectureLayerId;
  titleZh: string;
  titleEn: string;
  carrierZh: string;
  carrierEn: string;
  responsibilityZh: string;
  responsibilityEn: string;
  boundaryZh: string;
  boundaryEn: string;
}

export interface ArchitectureEntityCard extends EntityCopy {
  features: Feature[];
  counts: Record<FeatureState, number>;
  truthCounts: SingleTruthCounts;
  totalFeatures: number;
  totalFiles: number;
  blockedCount: number;
  unownedCount: number;
  upstreamEntityIds: string[];
  downstreamEntityIds: string[];
}

export interface ArchitectureLayer {
  id: ArchitectureLayerId;
  titleZh: string;
  titleEn: string;
  subtitleZh: string;
  subtitleEn: string;
  flowDownZh?: string;
  flowDownEn?: string;
  flowUpZh?: string;
  flowUpEn?: string;
  entities: ArchitectureEntityCard[];
}

export interface ArchitectureModel {
  mode: "canonical" | "generic";
  layers: ArchitectureLayer[];
  entityById: Record<string, ArchitectureEntityCard>;
  runtimeLayerCount: number;
  runtimeEntityCount: number;
  foundationEntityCount: number;
  totalMappedFeatures: number;
  totalFiles: number;
}

type CanonicalLayerSpec = Omit<ArchitectureLayer, "entities">;
interface CanonicalEntitySpec extends EntityCopy {
  featureIds: readonly string[];
  fallbackDomainIds?: readonly string[];
  upstreamEntityIds: readonly string[];
}

const layer = (
  id: ArchitectureLayerId,
  title: [string, string],
  subtitle: [string, string],
  flowDown?: [string, string],
  flowUp?: [string, string],
): CanonicalLayerSpec => ({
  id,
  titleZh: title[0],
  titleEn: title[1],
  subtitleZh: subtitle[0],
  subtitleEn: subtitle[1],
  ...(flowDown ? { flowDownZh: flowDown[0], flowDownEn: flowDown[1] } : {}),
  ...(flowUp ? { flowUpZh: flowUp[0], flowUpEn: flowUp[1] } : {}),
});

const entity = (
  id: string,
  layerId: ArchitectureLayerId,
  title: [string, string],
  carrier: [string, string],
  resp: [string, string],
  boundary: [string, string],
  featureIds: readonly string[],
  upstreamEntityIds: readonly string[],
  fallbackDomainIds?: readonly string[],
): CanonicalEntitySpec => ({
  id,
  layer: layerId,
  titleZh: title[0],
  titleEn: title[1],
  carrierZh: carrier[0],
  carrierEn: carrier[1],
  responsibilityZh: resp[0],
  responsibilityEn: resp[1],
  boundaryZh: boundary[0],
  boundaryEn: boundary[1],
  featureIds,
  upstreamEntityIds,
  ...(fallbackDomainIds ? { fallbackDomainIds } : {}),
});

const CANONICAL_LAYERS: readonly CanonicalLayerSpec[] = [
  layer(
    "interface",
    ["1. 交互与接入层", "1. Interface & Edge Layer"],
    [
      "多端控制台、加密信道与控制面 API / CLI 入口",
      "Multi-client web console, encrypted channel & control-plane API / CLI",
    ],
    ["人工指令 · 读模型查询", "Human commands · Read queries"],
    ["实时事件流 · 观测视图", "Live SSE stream · Read projections"],
  ),
  layer(
    "control",
    ["2. 编排与治理层", "2. Control & Governance Layer"],
    [
      "同步主循环调度、门禁集成与质量/安全/运维治理",
      "Synchronous loop, task dispatch, integration gates & ops governance",
    ],
    ["任务派发 · 门禁验收指令", "Task dispatch · Gate verification"],
    ["执行状态 · 评分与告警", "Execution results · Scorecards & alerts"],
  ),
  layer(
    "observation",
    ["3. 语义观测层", "3. Semantic Observation Layer"],
    [
      "终端尾屏解析、确定性规则分层与外置裁判模型中继",
      "Tail-screen parsing, deterministic rule tiers & isolated judge relay",
    ],
    ["观测结论写回账本", "Observation verdicts written to ledger"],
    ["终端尾屏 · 执行输出", "Terminal tail screens · Execution facts"],
  ),
  layer(
    "ledger",
    ["4. 事实账本层", "4. Event Ledger Layer"],
    [
      "只追加事件流、串行命令租约队列与受限权限存储边界",
      "Append-only event truth, serial command leases & RBAC isolation",
    ],
    ["串行命令租约 · 变更通知", "Serial command leases · Change notify"],
    ["事实事件 · 提交溯源", "Append-only events · Provenance"],
  ),
  layer(
    "execution",
    ["5. 隔离执行与节点层", "5. Execution & Workspace Substrate"],
    [
      "写时复制内容寻址工作区、多机节点网关与沙箱运行时",
      "CAS Merkle workspaces, signed node gateway & jailed agent runtime",
    ],
  ),
  layer(
    "foundation",
    ["底座与跨领域演进专项", "Foundation & Cross-Cutting Initiatives"],
    [
      "工作区工具链、系统架构文档与能力地图自身演进专项（非运行时依赖边）",
      "Workspace toolchain, system specs & feature-map self-evolution (non-runtime)",
    ],
  ),
];

const CANONICAL_ENTITIES: readonly CanonicalEntitySpec[] = [
  entity(
    "entity-edge-web",
    "interface",
    ["网页控制台与边缘接入", "Web Console & Edge"],
    ["边缘接入服务 · 网页控制台 · 端到端加密", "spawn-node-edge · Web/PWA · WebCrypto E2E"],
    [
      "承接多端网页控制台、实时事件流推送与浏览器端到端密封信道，集中呈现机群、终端、能力地图、成本与验收视图。",
      "Serves the thin Web/PWA console, live SSE stream fan-out, and browser E2E sealed channel across fleet, terminal, cost, and map views.",
    ],
    [
      "只通过控制面接口读取投影与提交人工指令；不直连主数据库，也不在前端持有状态真相。",
      "Reads projections and sends human commands strictly via the control-plane API; never connects to PostgreSQL.",
    ],
    [
      "cap-web-dashboard",
      "cap-feature-map-status",
      "cap-web-shell-design-system",
      "cap-web-home-core-lines",
      "cap-web-fleet-board",
      "cap-web-alerts-view",
      "cap-web-scorecard-cost",
      "cap-web-show-view",
      "cap-web-missions-view",
      "cap-web-rsi-view",
      "cap-web-session-trace-views",
      "cap-web-e2e-journeys",
    ],
    ["entity-cli-api"],
    ["domain-dashboard-web"],
  ),
  entity(
    "entity-cli-api",
    "interface",
    ["控制面服务与命令行", "Control Plane API & CLI"],
    ["主控命令行 · 本地只读与人工写入服务", "spawn CLI · spawn serve (IPC/HTTP)"],
    [
      "提供统一命令行分发与控制面读写接口，从账本读取只读视图投影，并对人工干预执行参数校验与幂等命令入队。",
      "Dispatches CLI commands and serves read projections from the ledger plus authenticated human command writes.",
    ],
    [
      "仅通过事件账本与命令队列交互，不直接调用编排器或拉起沙箱执行进程。",
      "Interacts strictly through the event ledger and command queue; never invokes orchestrators or sandboxes directly.",
    ],
    ["cap-cli-entrypoint", "cap-serve-http-api"],
    ["entity-event-ledger"],
  ),
  entity(
    "entity-orchestrator",
    "control",
    ["主循环与任务编排器", "Core Loop & Orchestrator"],
    ["主循环 · 事件桥接 · 任务派发 · 门禁集成", "Bridge · Dispatcher · Grading · Integrator"],
    [
      "驱动同步主循环、事件归一化、任务分派、监管升级、智能体难度评级与黑盒门禁集成，确保主干按显式同步点推进。",
      "Runs the sync loop, event Bridge, fleet dispatch, stall escalation, agent grading, and black-box integration gates along explicit sync points.",
    ],
    [
      "不内置推理框架与提示词工程，所有协作仅通过事件账本显式同步点交接。",
      "Implements no internal reasoning loop; layers coordinate strictly via logged sync points.",
    ],
    ["cap-bridge-events", "cap-mission-dispatch", "cap-rsi-integration-gate", "cap-agent-grading"],
    [
      "entity-event-ledger",
      "entity-observer-judge",
      "entity-workspace-cas",
      "entity-node-sandbox",
    ],
    ["domain-core-runtime", "domain-missions-fleet"],
  ),
  entity(
    "entity-ops-governance",
    "control",
    ["质量治理、安全与运维", "Ops, Security & Cost Governance"],
    ["评分卡 · 成本核算 · 密钥脱敏 · 备份部署", "Scorecard · Cost · Redact · Backup & Deploy"],
    [
      "度量化计算多维工程评分与用量成本，执行告警收敛、日志与归档脱敏防护、备份恢复演练及主机服务维护。",
      "Computes multi-axis autonomy scorecards and token spend, enforces secret redaction, runs backup/restore drills, and manages host services.",
    ],
    [
      "只提供度量、防护与运维能力，不直接决策任务派发或主干代码合入。",
      "Provides metrics, redaction, backup, and host ops without driving scheduling or merges.",
    ],
    [
      "cap-scorecard-and-cost",
      "cap-alerts-and-acks",
      "cap-secrets-and-masking",
      "cap-backup-and-drills",
      "cap-deploy-and-systemd",
    ],
    ["entity-event-ledger", "entity-orchestrator"],
    ["domain-observability-ops"],
  ),
  entity(
    "entity-observer-judge",
    "observation",
    ["语义观测与裁判中继", "Semantic Observer & Judge Relay"],
    ["尾屏解析 · 分级规则 · 隔离裁判代理", "Observer · Tail parser · spawn-jev & node-out"],
    [
      "解析终端尾屏并优先以确定性规则分类会话状态，仅对模糊边界经凭据隔离的出站中继请求裁判模型并落盘观测结论。",
      "Parses terminal tail screens using deterministic rule tiers first, invoking the isolated judge relay only on ambiguity to emit observations.",
    ],
    [
      "仅负责客观语义判定，绝不直接向工作终端发送输入或强行终止进程。",
      "Emits read-side semantic observations only; never injects input or kills worker processes.",
    ],
    ["cap-semantic-observer", "cap-jev-judge-relay"],
    ["entity-event-ledger", "entity-node-sandbox"],
    ["domain-observer-jev"],
  ),
  entity(
    "entity-event-ledger",
    "ledger",
    ["事实账本与命令队列", "Event Ledger & Command Queue"],
    [
      "PostgreSQL 事件账本 · 角色密钥派生 · 存储计量",
      "PostgreSQL 16 · CommandQueue · RBAC KDF · Lifecycle",
    ],
    [
      "承担全系统唯一事实真相来源：持久化只追加事件日志、串行命令租约队列、受限角色口令派生、提交溯源与空间治理。",
      "Acts as single source of truth via append-only events, per-session serial command leases, PBKDF2 role derivation, provenance, and disk quotas.",
    ],
    [
      "不直接托管大体积代码文件树，亦不对外网暴露免鉴权连接。",
      "Never stores raw working trees or accepts unauthenticated direct external clients.",
    ],
    ["cap-postgres-event-log", "cap-storage-lifecycle"],
    [],
    ["domain-storage-postgres"],
  ),
  entity(
    "entity-workspace-cas",
    "execution",
    ["工作区与内容寻址引擎", "Workspace & CAS Engine"],
    ["分块去重存储 · 写时复制工作区 · 仓库边界适配", "spawn-cas · D6Workspace · GitBorderAdapter"],
    [
      "管理内容寻址分块对象、Merkle 检查点与写时复制隔离工作区，并通过纯边界适配器与外部裸镜像同步进出提交。",
      "Provides content-addressed chunked storage, Merkle snapshots, and CoW workspaces with strict Git boundary projection at bare mirrors.",
    ],
    [
      "不在热路径工作区内运行重量级版本库子进程，不承载交互终端。",
      "Keeps hot-path workspaces Git-free and does not manage interactive terminal processes.",
    ],
    ["cap-cow-cas-workspaces", "cap-workspace-storage", "cap-git-workspaces"],
    ["entity-event-ledger"],
  ),
  entity(
    "entity-node-sandbox",
    "execution",
    ["节点网关与隔离沙箱运行时", "Node Gateway & Sandboxed Runtime"],
    [
      "签名节点网关（账本唯一入口） · 执行节点 · 隔离沙箱 · 独立终端守护",
      "Signed node gateway · Node daemon · Sandbox jail · Terminal daemon",
    ],
    [
      "由签名节点网关作为唯一受限入口向账本上报心跳与派发签名租约；各执行节点在文件系统与网络隔离沙箱及独立终端中运行多引擎智能体与黑盒门禁，流式回传会话归档与用量。",
      "Routes heartbeats and signed leases solely through the node gateway, executing multi-engine jailed agents and black-box gates with durable transcript and usage streaming.",
    ],
    [
      "远端执行节点零主库凭据、严禁直连数据库（仅经签名节点网关通信）；单节点或单沙箱故障严格隔离且可安全回退。",
      "Remote nodes hold zero control-plane DB credentials and never connect to PostgreSQL directly; faults stay isolated.",
    ],
    [
      "cap-node-registry",
      "cap-herdr-runner",
      "cap-transcript-archive",
      "cap-resource-envelopes",
    ],
    ["entity-event-ledger", "entity-workspace-cas"],
    ["domain-host-execution"],
  ),
  entity(
    "entity-foundation-base",
    "foundation",
    ["工程底座与规范文档", "Workspace Toolchain & System Docs"],
    ["构建清单 · 锁定工具链 · 架构规范文档", "Cargo Workspace · Toolchain Pinning · Architecture Docs"],
    [
      "统一锁定编译工具链、格式化规范与跨模块系统契约文档，维持零不安全代码与接口一致性的静态护栏。",
      "Pins workspace build manifests, formatter constraints, and bilingual architecture contracts that anchor every crate and service.",
    ],
    [
      "只约束工程规范与编译基线，不承载运行时状态或请求流量。",
      "Defines static build/spec guardrails only; carries no runtime control flow.",
    ],
    ["cap-workspace-toolchain", "cap-project-documentation"],
    [],
    ["domain-workspace-foundation"],
  ),
  entity(
    "entity-evolution-initiatives",
    "foundation",
    ["能力地图与代码依赖真值", "Feature Map & Code Dependency Truth"],
    [
      "导图与覆盖率审计 · 代码依赖真值 · 游离文件识别",
      "MindMap · Coverage Audit · Dependency Truth · Wild-File Scan",
    ],
    [
      "沉淀能力注册表覆盖率审计、游离文件识别与代码依赖真值核验，作为工程自观测工具链。",
      "Drives feature-map UX, unassociated-file scanning, and code-graph dependency truth checking as self-introspection tooling.",
    ],
    [
      "面向工程可观测性治理，不接入生产核心控制流，也不改变运行时实体拓扑。",
      "Governs self-introspection tooling without altering runtime data flow.",
    ],
    ["cap-feature-dependency-truth"],
    [],
  ),
];

const CANONICAL_SIGNATURE_IDS = new Set([
  "domain-core-runtime",
  "domain-storage-postgres",
  "domain-host-execution",
  "domain-dashboard-web",
  "cap-bridge-events",
  "cap-postgres-event-log",
  "cap-serve-http-api",
  "cap-herdr-runner",
  "cap-mission-dispatch",
  "cap-node-registry",
]);

const STATE_RANK: Record<FeatureState, number> = {
  planned: 0,
  implemented: 1,
  verified: 2,
  live: 3,
};

function summarizeFeatures(features: readonly Feature[]) {
  const counts: Record<FeatureState, number> = { planned: 0, implemented: 0, verified: 0, live: 0 };
  const truthCounts = emptySingleTruthCounts();
  const files = new Set<string>();
  let blockedCount = 0;
  let unownedCount = 0;
  for (const f of features) {
    counts[f.state] += 1;
    truthCounts[f.single_truth.kind] += 1;
    if (f.blocked) blockedCount += 1;
    if (f.unowned) unownedCount += 1;
    for (const file of f.files) if (file) files.add(file);
  }
  return { counts, truthCounts, totalFiles: files.size, blockedCount, unownedCount };
}

const sortEntityFeatures = (features: Feature[]): Feature[] =>
  [...features].sort(
    (a, b) =>
      (b.blocked ? 1 : 0) - (a.blocked ? 1 : 0) ||
      (a.kind === "domain" ? 1 : 0) - (b.kind === "domain" ? 1 : 0) ||
      b.files.length - a.files.length ||
      STATE_RANK[a.state] - STATE_RANK[b.state] ||
      a.id.localeCompare(b.id),
  );

function buildEntityCard(
  meta: EntityCopy,
  features: Feature[],
  upstreamEntityIds: string[],
): ArchitectureEntityCard {
  return {
    ...meta,
    features,
    ...summarizeFeatures(features),
    totalFeatures: features.length,
    upstreamEntityIds,
    downstreamEntityIds: [],
  };
}

function finalizeModel(
  mode: "canonical" | "generic",
  cards: ArchitectureEntityCard[],
  layerSpecs: readonly CanonicalLayerSpec[],
): ArchitectureModel {
  const entityById: Record<string, ArchitectureEntityCard> = {};
  const uniqueFiles = new Set<string>();
  let totalMappedFeatures = 0;
  const up = new Map<string, Set<string>>();
  const down = new Map<string, Set<string>>();
  const order = new Map<string, number>();

  cards.forEach((c, i) => {
    entityById[c.id] = c;
    order.set(c.id, i);
    up.set(c.id, new Set());
    down.set(c.id, new Set());
    totalMappedFeatures += c.features.length;
    for (const f of c.features) for (const file of f.files) if (file) uniqueFiles.add(file);
  });

  for (const c of cards) {
    for (const u of c.upstreamEntityIds) {
      if (u !== c.id && entityById[u]) {
        up.get(c.id)!.add(u);
        down.get(u)!.add(c.id);
      }
    }
    for (const d of c.downstreamEntityIds) {
      if (d !== c.id && entityById[d]) {
        down.get(c.id)!.add(d);
        up.get(d)!.add(c.id);
      }
    }
  }
  const byOrder = (a: string, b: string) =>
    (order.get(a) ?? Number.MAX_SAFE_INTEGER) - (order.get(b) ?? Number.MAX_SAFE_INTEGER);
  for (const c of cards) {
    c.upstreamEntityIds = [...up.get(c.id)!].sort(byOrder);
    c.downstreamEntityIds = [...down.get(c.id)!].sort(byOrder);
  }

  const layers = layerSpecs
    .map((l) => ({ ...l, entities: cards.filter((c) => c.layer === l.id) }))
    .filter((l) => l.entities.length > 0);
  const runtimeLayers = layers.filter((l) => l.id !== "foundation");
  const foundationLayers = layers.filter((l) => l.id === "foundation");
  return {
    mode,
    layers,
    entityById,
    runtimeLayerCount: runtimeLayers.length,
    runtimeEntityCount: runtimeLayers.reduce((s, l) => s + l.entities.length, 0),
    foundationEntityCount: foundationLayers.reduce((s, l) => s + l.entities.length, 0),
    totalMappedFeatures,
    totalFiles: uniqueFiles.size,
  };
}

function buildCanonicalArchitecture(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  const buckets = new Map<string, Feature[]>(CANONICAL_ENTITIES.map((s) => [s.id, []]));
  const directTarget = new Map<string, string>();
  const domainTarget = new Map<string, string>();
  for (const s of CANONICAL_ENTITIES) {
    for (const fid of s.featureIds) directTarget.set(fid, s.id);
    for (const did of s.fallbackDomainIds ?? []) domainTarget.set(did, s.id);
  }
  const byId = new Map(mission.features.map((f) => [f.id, f]));
  const assigned = new Set<string>();
  const matchedDomains = new Set<string>();
  const markAncestors = (start: string | null) => {
    const seen = new Set<string>();
    for (let cur = start; cur && !seen.has(cur); cur = byId.get(cur)?.parent ?? null) {
      seen.add(cur);
      matchedDomains.add(cur);
    }
  };
  for (const f of mission.features) {
    const eid = directTarget.get(f.id);
    if (!eid) continue;
    buckets.get(eid)!.push(f);
    assigned.add(f.id);
    markAncestors(f.parent);
  }
  for (const f of mission.features) {
    if (assigned.has(f.id) || f.kind === "domain") continue;
    const seen = new Set<string>([f.id]);
    let inherited: string | null = null;
    for (let cur = f.parent; cur && !seen.has(cur); cur = byId.get(cur)?.parent ?? null) {
      seen.add(cur);
      const hit = directTarget.get(cur) ?? domainTarget.get(cur);
      if (hit) {
        inherited = hit;
        break;
      }
    }
    buckets.get(inherited ?? "entity-foundation-base")!.push(f);
    assigned.add(f.id);
    markAncestors(f.parent);
  }
  for (const f of mission.features) {
    if (assigned.has(f.id) || f.kind !== "domain" || matchedDomains.has(f.id)) continue;
    const eid = domainTarget.get(f.id);
    if (eid) {
      buckets.get(eid)!.push(f);
      assigned.add(f.id);
    }
  }

  const featureToEntity = new Map<string, string>();
  for (const [eid, list] of buckets) for (const f of list) featureToEntity.set(f.id, eid);
  const dynamicUpstreams = new Map(
    CANONICAL_ENTITIES.map((s) => [s.id, new Set(s.upstreamEntityIds)]),
  );
  for (const [srcId, rels] of Object.entries(relationIndex.outgoing)) {
    const srcEntity = featureToEntity.get(srcId);
    if (!srcEntity) continue;
    for (const rel of rels) {
      if (rel.kind !== "blocks") continue;
      const dstEntity = featureToEntity.get(rel.target);
      if (dstEntity && dstEntity !== srcEntity) dynamicUpstreams.get(dstEntity)?.add(srcEntity);
    }
  }

  const cards = CANONICAL_ENTITIES.flatMap((s) => {
    const bound = sortEntityFeatures(buckets.get(s.id) ?? []);
    return bound.length === 0 && s.layer === "foundation"
      ? []
      : [buildEntityCard(s, bound, [...(dynamicUpstreams.get(s.id) ?? [])])];
  });
  return finalizeModel("canonical", cards, CANONICAL_LAYERS);
}

const UPSTREAM_RELS = new Set(["depends_on", "implements", "extends", "documented_by"]);

function buildGenericArchitecture(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  const tree = buildFeatureMindMapTree(mission, { groupingMode: "auto" });
  const featureToEntity = new Map<string, string>();
  const rawEntities: Array<{ meta: EntityCopy; features: Feature[] }> = [];

  for (const topId of tree.nodes[tree.rootId]?.children ?? []) {
    const topNode = tree.nodes[topId];
    if (!topNode) continue;
    const allInBranch: Feature[] = [];
    const stack = [topId];
    const seen = new Set<string>();
    while (stack.length > 0) {
      const curId = stack.pop()!;
      if (seen.has(curId)) continue;
      seen.add(curId);
      const n = tree.nodes[curId];
      if (!n) continue;
      if (n.feature) allInBranch.push(n.feature);
      stack.push(...n.children);
    }
    const topFeature = topNode.feature;
    const children = allInBranch.filter((f) => f.id !== topFeature?.id);
    const bound = topFeature?.kind === "domain" && children.length > 0 ? children : allInBranch;
    const entityId = `entity:${topId}`;
    for (const f of bound) featureToEntity.set(f.id, entityId);
    if (topFeature) featureToEntity.set(topFeature.id, entityId);
    const titleEn = topFeature?.title ?? topNode.title;
    rawEntities.push({
      features: sortEntityFeatures(bound),
      meta: {
        id: entityId,
        layer: "control",
        titleZh: topFeature?.title_zh ?? titleEn,
        titleEn,
        carrierZh: `${topFeature ? "模块组" : "主题分组"} · ${bound.length} 项能力`,
        carrierEn: `${topFeature ? "Domain group" : "Topic cluster"} · ${bound.length} items`,
        responsibilityZh:
          topFeature?.summary_zh ??
          topFeature?.summary ??
          `聚合当前域下的 ${bound.length} 项子能力与演进交付状态。`,
        responsibilityEn:
          topFeature?.summary ??
          `Owns ${bound.length} mapped capability item${bound.length === 1 ? "" : "s"} in this domain.`,
        boundaryZh: "与其他领域边界通过能力依赖连线与显式交接点解耦。",
        boundaryEn: "Decoupled from sibling domains via explicit capability dependency contracts.",
      },
    });
  }

  const upstreamSets = new Map(rawEntities.map((e) => [e.meta.id, new Set<string>()]));
  for (const [srcId, rels] of Object.entries(relationIndex.outgoing)) {
    const srcEntity = featureToEntity.get(srcId);
    if (!srcEntity) continue;
    for (const rel of rels) {
      const dstEntity = featureToEntity.get(rel.target);
      if (!dstEntity || dstEntity === srcEntity) continue;
      if (UPSTREAM_RELS.has(rel.kind)) upstreamSets.get(srcEntity)?.add(dstEntity);
      else if (rel.kind === "blocks") upstreamSets.get(dstEntity)?.add(srcEntity);
    }
  }

  const cards = rawEntities.map((e) =>
    buildEntityCard(e.meta, e.features, [...(upstreamSets.get(e.meta.id) ?? [])]),
  );
  return finalizeModel("generic", cards, [
    layer(
      "control",
      ["领域实体与能力职责", "Domain Entities & Responsibilities"],
      [
        "按任务能力拓扑自动聚合的领域职责单元",
        "Domain responsibility units grouped from this mission's capability tree",
      ],
    ),
  ]);
}

export function buildArchitectureModel(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  const hits = mission.features.filter((f) => CANONICAL_SIGNATURE_IDS.has(f.id)).length;
  return hits >= 3
    ? buildCanonicalArchitecture(mission, relationIndex)
    : buildGenericArchitecture(mission, relationIndex);
}

export function entityRelationRole(
  focusedEntityId: string | null,
  entityId: string,
  entityById: Readonly<Record<string, ArchitectureEntityCard>>,
): EntityRelationRole {
  if (!focusedEntityId) return "neutral";
  if (entityId === focusedEntityId) return "focused";
  const focused = entityById[focusedEntityId];
  if (!focused) return "neutral";
  if (focused.upstreamEntityIds.includes(entityId)) return "upstream";
  if (focused.downstreamEntityIds.includes(entityId)) return "downstream";
  return "neutral";
}

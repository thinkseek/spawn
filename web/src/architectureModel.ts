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

export interface ArchitectureEntityCard {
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

interface CanonicalEntitySpec {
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
  featureIds: readonly string[];
  fallbackDomainIds?: readonly string[];
  upstreamEntityIds: readonly string[];
}

const CANONICAL_LAYERS: readonly CanonicalLayerSpec[] = [
  {
    id: "interface",
    titleZh: "1. 交互与接入层",
    titleEn: "1. Interface & Edge Layer",
    subtitleZh: "多端控制台、加密信道与控制面 API / CLI 入口",
    subtitleEn: "Multi-client web console, encrypted channel & control-plane API / CLI",
    flowDownZh: "人工指令 · 读模型查询",
    flowDownEn: "Human commands · Read queries",
    flowUpZh: "实时事件流 · 观测视图",
    flowUpEn: "Live SSE stream · Read projections",
  },
  {
    id: "control",
    titleZh: "2. 编排与治理层",
    titleEn: "2. Control & Governance Layer",
    subtitleZh: "同步主循环调度、门禁集成与质量/安全/运维治理",
    subtitleEn: "Synchronous loop, task dispatch, integration gates & ops governance",
    flowDownZh: "任务派发 · 门禁验收指令",
    flowDownEn: "Task dispatch · Gate verification",
    flowUpZh: "执行状态 · 评分与告警",
    flowUpEn: "Execution results · Scorecards & alerts",
  },
  {
    id: "observation",
    titleZh: "3. 语义观测层",
    titleEn: "3. Semantic Observation Layer",
    subtitleZh: "终端尾屏解析、确定性规则分层与外置裁判模型中继",
    subtitleEn: "Tail-screen parsing, deterministic rule tiers & isolated judge relay",
    flowDownZh: "观测结论写回账本",
    flowDownEn: "Observation verdicts written to ledger",
    flowUpZh: "终端尾屏 · 执行输出",
    flowUpEn: "Terminal tail screens · Execution facts",
  },
  {
    id: "ledger",
    titleZh: "4. 事实账本层",
    titleEn: "4. Event Ledger Layer",
    subtitleZh: "只追加事件流、串行命令租约队列与受限权限存储边界",
    subtitleEn: "Append-only event truth, serial command leases & RBAC isolation",
    flowDownZh: "串行命令租约 · 变更通知",
    flowDownEn: "Serial command leases · Change notify",
    flowUpZh: "事实事件 · 提交溯源",
    flowUpEn: "Append-only events · Provenance",
  },
  {
    id: "execution",
    titleZh: "5. 隔离执行与节点层",
    titleEn: "5. Execution & Workspace Substrate",
    subtitleZh: "写时复制内容寻址工作区、多机节点网关与沙箱运行时",
    subtitleEn: "CAS Merkle workspaces, signed node gateway & jailed agent runtime",
  },
  {
    id: "foundation",
    titleZh: "底座与跨领域演进专项",
    titleEn: "Foundation & Cross-Cutting Initiatives",
    subtitleZh: "工作区工具链、系统架构文档与能力地图自身演进专项（非运行时依赖边）",
    subtitleEn: "Workspace toolchain, system specs & feature-map self-evolution (non-runtime)",
  },
];

const CANONICAL_ENTITIES: readonly CanonicalEntitySpec[] = [
  {
    id: "entity-edge-web",
    layer: "interface",
    titleZh: "网页控制台与边缘接入",
    titleEn: "Web Console & Edge",
    carrierZh: "边缘接入服务 · 网页控制台 · 端到端加密",
    carrierEn: "spawn-node-edge · Web/PWA · WebCrypto E2E",
    responsibilityZh:
      "承接多端网页控制台、实时事件流推送与浏览器端到端密封信道，集中呈现机群、终端、能力地图、成本与验收视图。",
    responsibilityEn:
      "Serves the thin Web/PWA console, live SSE stream fan-out, and browser E2E sealed channel across fleet, terminal, cost, and map views.",
    boundaryZh: "只通过控制面接口读取投影与提交人工指令；不直连主数据库，也不在前端持有状态真相。",
    boundaryEn:
      "Reads projections and sends human commands strictly via the control-plane API; never connects to PostgreSQL.",
    featureIds: [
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
    fallbackDomainIds: ["domain-dashboard-web"],
    upstreamEntityIds: ["entity-cli-api"],
  },
  {
    id: "entity-cli-api",
    layer: "interface",
    titleZh: "控制面服务与命令行",
    titleEn: "Control Plane API & CLI",
    carrierZh: "主控命令行 · 本地只读与人工写入服务",
    carrierEn: "spawn CLI · spawn serve (IPC/HTTP)",
    responsibilityZh:
      "提供统一命令行分发与控制面读写接口，从账本读取只读视图投影，并对人工干预执行参数校验与幂等命令入队。",
    responsibilityEn:
      "Dispatches CLI commands and serves read projections from the ledger plus authenticated human command writes.",
    boundaryZh: "仅通过事件账本与命令队列交互，不直接调用编排器或拉起沙箱执行进程。",
    boundaryEn:
      "Interacts strictly through the event ledger and command queue; never invokes orchestrators or sandboxes directly.",
    featureIds: ["cap-cli-entrypoint", "cap-serve-http-api"],
    upstreamEntityIds: ["entity-event-ledger"],
  },
  {
    id: "entity-orchestrator",
    layer: "control",
    titleZh: "主循环与任务编排器",
    titleEn: "Core Loop & Orchestrator",
    carrierZh: "主循环 · 事件桥接 · 任务派发 · 门禁集成",
    carrierEn: "Bridge · Dispatcher · Grading · Integrator",
    responsibilityZh:
      "驱动同步主循环、事件归一化、任务分派、监管升级、智能体难度评级与黑盒门禁集成，确保主干按显式同步点推进。",
    responsibilityEn:
      "Runs the sync loop, event Bridge, fleet dispatch, stall escalation, agent grading, and black-box integration gates along explicit sync points.",
    boundaryZh: "不内置推理框架与提示词工程，所有协作仅通过事件账本显式同步点交接。",
    boundaryEn:
      "Implements no internal reasoning loop; layers coordinate strictly via logged sync points.",
    featureIds: [
      "cap-bridge-events",
      "cap-mission-dispatch",
      "cap-rsi-integration-gate",
      "cap-agent-grading",
    ],
    fallbackDomainIds: ["domain-core-runtime", "domain-missions-fleet"],
    upstreamEntityIds: [
      "entity-event-ledger",
      "entity-observer-judge",
      "entity-workspace-cas",
      "entity-node-sandbox",
    ],
  },
  {
    id: "entity-ops-governance",
    layer: "control",
    titleZh: "质量治理、安全与运维",
    titleEn: "Ops, Security & Cost Governance",
    carrierZh: "评分卡 · 成本核算 · 密钥脱敏 · 备份部署",
    carrierEn: "Scorecard · Cost · Redact · Backup & Deploy",
    responsibilityZh:
      "度量化计算多维工程评分与用量成本，执行告警收敛、日志与归档脱敏防护、备份恢复演练及主机服务维护。",
    responsibilityEn:
      "Computes multi-axis autonomy scorecards and token spend, enforces secret redaction, runs backup/restore drills, and manages host services.",
    boundaryZh: "只提供度量、防护与运维能力，不直接决策任务派发或主干代码合入。",
    boundaryEn:
      "Provides metrics, redaction, backup, and host ops without driving scheduling or merges.",
    featureIds: [
      "cap-scorecard-and-cost",
      "cap-alerts-and-acks",
      "cap-secrets-and-masking",
      "cap-backup-and-drills",
      "cap-deploy-and-systemd",
    ],
    fallbackDomainIds: ["domain-observability-ops"],
    upstreamEntityIds: ["entity-event-ledger", "entity-orchestrator"],
  },
  {
    id: "entity-observer-judge",
    layer: "observation",
    titleZh: "语义观测与裁判中继",
    titleEn: "Semantic Observer & Judge Relay",
    carrierZh: "尾屏解析 · 分级规则 · 隔离裁判代理",
    carrierEn: "Observer · Tail parser · spawn-jev & node-out",
    responsibilityZh:
      "解析终端尾屏并优先以确定性规则分类会话状态，仅对模糊边界经凭据隔离的出站中继请求裁判模型并落盘观测结论。",
    responsibilityEn:
      "Parses terminal tail screens using deterministic rule tiers first, invoking the isolated judge relay only on ambiguity to emit observations.",
    boundaryZh: "仅负责客观语义判定，绝不直接向工作终端发送输入或强行终止进程。",
    boundaryEn:
      "Emits read-side semantic observations only; never injects input or kills worker processes.",
    featureIds: ["cap-semantic-observer", "cap-jev-judge-relay"],
    fallbackDomainIds: ["domain-observer-jev"],
    upstreamEntityIds: ["entity-event-ledger", "entity-node-sandbox"],
  },
  {
    id: "entity-event-ledger",
    layer: "ledger",
    titleZh: "事实账本与命令队列",
    titleEn: "Event Ledger & Command Queue",
    carrierZh: "PostgreSQL 事件账本 · 角色密钥派生 · 存储计量",
    carrierEn: "PostgreSQL 16 · CommandQueue · RBAC KDF · Lifecycle",
    responsibilityZh:
      "承担全系统唯一事实真相来源：持久化只追加事件日志、串行命令租约队列、受限角色口令派生、提交溯源与空间治理。",
    responsibilityEn:
      "Acts as single source of truth via append-only events, per-session serial command leases, PBKDF2 role derivation, provenance, and disk quotas.",
    boundaryZh: "不直接托管大体积代码文件树，亦不对外网暴露免鉴权连接。",
    boundaryEn:
      "Never stores raw working trees or accepts unauthenticated direct external clients.",
    featureIds: ["cap-postgres-event-log", "cap-storage-lifecycle"],
    fallbackDomainIds: ["domain-storage-postgres"],
    upstreamEntityIds: [],
  },
  {
    id: "entity-workspace-cas",
    layer: "execution",
    titleZh: "工作区与内容寻址引擎",
    titleEn: "Workspace & CAS Engine",
    carrierZh: "分块去重存储 · 写时复制工作区 · 仓库边界适配",
    carrierEn: "spawn-cas · D6Workspace · GitBorderAdapter",
    responsibilityZh:
      "管理内容寻址分块对象、Merkle 检查点与写时复制隔离工作区，并通过纯边界适配器与外部裸镜像同步进出提交。",
    responsibilityEn:
      "Provides content-addressed chunked storage, Merkle snapshots, and CoW workspaces with strict Git boundary projection at bare mirrors.",
    boundaryZh: "不在热路径工作区内运行重量级版本库子进程，不承载交互终端。",
    boundaryEn:
      "Keeps hot-path workspaces Git-free and does not manage interactive terminal processes.",
    featureIds: ["cap-cow-cas-workspaces", "cap-workspace-storage", "cap-git-workspaces"],
    upstreamEntityIds: ["entity-event-ledger"],
  },
  {
    id: "entity-node-sandbox",
    layer: "execution",
    titleZh: "节点网关与隔离沙箱运行时",
    titleEn: "Node Gateway & Sandboxed Runtime",
    carrierZh: "签名节点网关（账本唯一入口） · 执行节点 · 隔离沙箱 · 独立终端守护",
    carrierEn: "Signed node gateway · Node daemon · Sandbox jail · Terminal daemon",
    responsibilityZh:
      "由签名节点网关作为唯一受限入口向账本上报心跳与派发签名租约；各执行节点在文件系统与网络隔离沙箱及独立终端中运行多引擎智能体与黑盒门禁，流式回传会话归档与用量。",
    responsibilityEn:
      "Routes heartbeats and signed leases solely through the node gateway, executing multi-engine jailed agents and black-box gates with durable transcript and usage streaming.",
    boundaryZh:
      "远端执行节点零主库凭据、严禁直连数据库（仅经签名节点网关通信）；单节点或单沙箱故障严格隔离且可安全回退。",
    boundaryEn:
      "Remote nodes hold zero control-plane DB credentials and never connect to PostgreSQL directly; faults stay isolated.",
    featureIds: [
      "cap-node-registry",
      "cap-herdr-runner",
      "cap-transcript-archive",
      "cap-resource-envelopes",
    ],
    fallbackDomainIds: ["domain-host-execution"],
    upstreamEntityIds: ["entity-event-ledger", "entity-workspace-cas"],
  },
  {
    id: "entity-foundation-base",
    layer: "foundation",
    titleZh: "工程底座与规范文档",
    titleEn: "Workspace Toolchain & System Docs",
    carrierZh: "构建清单 · 锁定工具链 · 架构规范文档",
    carrierEn: "Cargo Workspace · Toolchain Pinning · Architecture Docs",
    responsibilityZh:
      "统一锁定编译工具链、格式化规范与跨模块系统契约文档，维持零不安全代码与接口一致性的静态护栏。",
    responsibilityEn:
      "Pins workspace build manifests, formatter constraints, and bilingual architecture contracts that anchor every crate and service.",
    boundaryZh: "只约束工程规范与编译基线，不承载运行时状态或请求流量。",
    boundaryEn: "Defines static build/spec guardrails only; carries no runtime control flow.",
    featureIds: ["cap-workspace-toolchain", "cap-project-documentation"],
    fallbackDomainIds: ["domain-workspace-foundation"],
    upstreamEntityIds: [],
  },
  {
    id: "entity-evolution-initiatives",
    layer: "foundation",
    titleZh: "能力地图与代码依赖真值",
    titleEn: "Feature Map & Code Dependency Truth",
    carrierZh: "导图与覆盖率审计 · 代码依赖真值 · 游离文件识别",
    carrierEn: "MindMap · Coverage Audit · Dependency Truth · Wild-File Scan",
    responsibilityZh:
      "沉淀能力注册表覆盖率审计、游离文件识别与代码依赖真值核验，作为工程自观测工具链。",
    responsibilityEn:
      "Drives feature-map UX, unassociated-file scanning, and code-graph dependency truth checking as self-introspection tooling.",
    boundaryZh: "面向工程可观测性治理，不接入生产核心控制流，也不改变运行时实体拓扑。",
    boundaryEn: "Governs self-introspection tooling without altering runtime data flow.",
    featureIds: ["cap-feature-dependency-truth"],
    upstreamEntityIds: [],
  },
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

function finalizeSymmetry(
  cards: ArchitectureEntityCard[],
  entityById: Record<string, ArchitectureEntityCard>,
): void {
  const up = new Map<string, Set<string>>();
  const down = new Map<string, Set<string>>();
  const order = new Map<string, number>();
  cards.forEach((c, i) => {
    order.set(c.id, i);
    up.set(c.id, new Set());
    down.set(c.id, new Set());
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

  const entityById: Record<string, ArchitectureEntityCard> = {};
  const allCards: ArchitectureEntityCard[] = [];
  const uniqueFiles = new Set<string>();
  let totalMappedFeatures = 0;

  for (const s of CANONICAL_ENTITIES) {
    const bound = sortEntityFeatures(buckets.get(s.id) ?? []);
    if (bound.length === 0 && s.layer === "foundation") continue;
    const stats = summarizeFeatures(bound);
    const card: ArchitectureEntityCard = {
      id: s.id,
      layer: s.layer,
      titleZh: s.titleZh,
      titleEn: s.titleEn,
      carrierZh: s.carrierZh,
      carrierEn: s.carrierEn,
      responsibilityZh: s.responsibilityZh,
      responsibilityEn: s.responsibilityEn,
      boundaryZh: s.boundaryZh,
      boundaryEn: s.boundaryEn,
      features: bound,
      ...stats,
      totalFeatures: bound.length,
      upstreamEntityIds: [...(dynamicUpstreams.get(s.id) ?? [])],
      downstreamEntityIds: [],
    };
    entityById[card.id] = card;
    allCards.push(card);
    totalMappedFeatures += bound.length;
    for (const f of bound) for (const file of f.files) if (file) uniqueFiles.add(file);
  }

  finalizeSymmetry(allCards, entityById);
  const layers = CANONICAL_LAYERS.map((l) => ({
    ...l,
    entities: allCards.filter((c) => c.layer === l.id),
  })).filter((l) => l.entities.length > 0);
  const runtimeLayers = layers.filter((l) => l.id !== "foundation");
  const foundationLayers = layers.filter((l) => l.id === "foundation");
  return {
    mode: "canonical",
    layers,
    entityById,
    runtimeLayerCount: runtimeLayers.length,
    runtimeEntityCount: runtimeLayers.reduce((s, l) => s + l.entities.length, 0),
    foundationEntityCount: foundationLayers.reduce((s, l) => s + l.entities.length, 0),
    totalMappedFeatures,
    totalFiles: uniqueFiles.size,
  };
}

function buildGenericArchitecture(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  const tree = buildFeatureMindMapTree(mission, { groupingMode: "auto" });
  const topIds = tree.nodes[tree.rootId]?.children ?? [];
  const featureToEntity = new Map<string, string>();
  const rawEntities: Array<{
    id: string;
    features: Feature[];
    titleZh: string;
    titleEn: string;
    summaryZh: string;
    summaryEn: string;
    kindLabelZh: string;
    kindLabelEn: string;
  }> = [];

  for (const topId of topIds) {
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
      id: entityId,
      features: sortEntityFeatures(bound),
      titleZh: topFeature?.title_zh ?? titleEn,
      titleEn,
      summaryZh:
        topFeature?.summary_zh ??
        topFeature?.summary ??
        `聚合当前域下的 ${bound.length} 项子能力与演进交付状态。`,
      summaryEn:
        topFeature?.summary ??
        `Owns ${bound.length} mapped capability item${bound.length === 1 ? "" : "s"} in this domain.`,
      kindLabelZh: `${topFeature ? "模块组" : "主题分组"} · ${bound.length} 项能力`,
      kindLabelEn: `${topFeature ? "Domain group" : "Topic cluster"} · ${bound.length} items`,
    });
  }

  const upstreamSets = new Map(rawEntities.map((e) => [e.id, new Set<string>()]));
  for (const [srcId, rels] of Object.entries(relationIndex.outgoing)) {
    const srcEntity = featureToEntity.get(srcId);
    if (!srcEntity) continue;
    for (const rel of rels) {
      const dstEntity = featureToEntity.get(rel.target);
      if (!dstEntity || dstEntity === srcEntity) continue;
      if (
        rel.kind === "depends_on" ||
        rel.kind === "implements" ||
        rel.kind === "extends" ||
        rel.kind === "documented_by"
      ) {
        upstreamSets.get(srcEntity)?.add(dstEntity);
      } else if (rel.kind === "blocks") {
        upstreamSets.get(dstEntity)?.add(srcEntity);
      }
    }
  }

  const cards: ArchitectureEntityCard[] = [];
  const entityById: Record<string, ArchitectureEntityCard> = {};
  const uniqueFiles = new Set<string>();
  let totalMappedFeatures = 0;

  for (const e of rawEntities) {
    const stats = summarizeFeatures(e.features);
    totalMappedFeatures += e.features.length;
    for (const f of e.features) for (const file of f.files) if (file) uniqueFiles.add(file);
    const card: ArchitectureEntityCard = {
      id: e.id,
      layer: "control",
      titleZh: e.titleZh,
      titleEn: e.titleEn,
      carrierZh: e.kindLabelZh,
      carrierEn: e.kindLabelEn,
      responsibilityZh: e.summaryZh,
      responsibilityEn: e.summaryEn,
      boundaryZh: "与其他领域边界通过能力依赖连线与显式交接点解耦。",
      boundaryEn: "Decoupled from sibling domains via explicit capability dependency contracts.",
      features: e.features,
      ...stats,
      totalFeatures: e.features.length,
      upstreamEntityIds: [...(upstreamSets.get(e.id) ?? [])],
      downstreamEntityIds: [],
    };
    cards.push(card);
    entityById[card.id] = card;
  }

  finalizeSymmetry(cards, entityById);
  const layers: ArchitectureLayer[] = cards.length
    ? [
        {
          id: "control",
          titleZh: "领域实体与能力职责",
          titleEn: "Domain Entities & Responsibilities",
          subtitleZh: "按任务能力拓扑自动聚合的领域职责单元",
          subtitleEn: "Domain responsibility units grouped from this mission's capability tree",
          entities: cards,
        },
      ]
    : [];
  return {
    mode: "generic",
    layers,
    entityById,
    runtimeLayerCount: layers.length,
    runtimeEntityCount: cards.length,
    foundationEntityCount: 0,
    totalMappedFeatures,
    totalFiles: uniqueFiles.size,
  };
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

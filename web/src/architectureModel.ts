// Pure architecture entities & responsibilities model for `#/features`.
//
// Maps Spawn's capability registry into layered architectural entities with
// explicit responsibilities, boundaries ("what it does NOT do"), live status
// rollups, file counts, and clean entity-to-entity upstream/downstream edges.
// Zero React or DOM imports so it is directly testable under `node --test`.

import { emptySingleTruthCounts, type Feature, type FeatureMission, type FeatureState, type SingleTruthCounts } from "./features.ts";
import type { RelationIndex } from "./featuresGraph.ts";
import { buildFeatureMindMapTree } from "./featuresGraph.ts";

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

interface CanonicalLayerSpec {
  id: ArchitectureLayerId;
  titleZh: string;
  titleEn: string;
  subtitleZh: string;
  subtitleEn: string;
  flowDownZh?: string;
  flowDownEn?: string;
  flowUpZh?: string;
  flowUpEn?: string;
}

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
    boundaryEn: "Reads projections and sends human commands strictly via the control-plane API; never connects to PostgreSQL.",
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
    boundaryEn: "Interacts strictly through the event ledger and command queue; never invokes orchestrators or sandboxes directly.",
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
    boundaryEn: "Implements no internal reasoning loop; layers coordinate strictly via logged sync points.",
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
    boundaryEn: "Provides metrics, redaction, backup, and host ops without driving scheduling or merges.",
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
    boundaryEn: "Emits read-side semantic observations only; never injects input or kills worker processes.",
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
    boundaryEn: "Never stores raw working trees or accepts unauthenticated direct external clients.",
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
    boundaryEn: "Keeps hot-path workspaces Git-free and does not manage interactive terminal processes.",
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
    boundaryZh: "远端执行节点零主库凭据、严禁直连数据库（仅经签名节点网关通信）；单节点或单沙箱故障严格隔离且可安全回退。",
    boundaryEn: "Remote nodes hold zero control-plane DB credentials and never connect to PostgreSQL directly; faults stay isolated.",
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
    titleZh: "能力地图与多机演进专项",
    titleEn: "Feature Map & Multi-Machine Initiatives",
    carrierZh: "导图与覆盖率审计 · 代码依赖真值 · 多机预研",
    carrierEn: "MindMap · Coverage · Dep Truth · Multi-Node Research",
    responsibilityZh:
      "沉淀能力注册表覆盖率审计、游离文件识别、代码依赖真值核验及多机分布式计算存储预研方案。",
    responsibilityEn:
      "Drives feature-map UX, unassociated-file scanning, code-graph dependency truth checking, and multi-machine research specs.",
    boundaryZh: "面向工程可观测性与预研治理，不接入生产核心控制流，也不改变运行时实体拓扑。",
    boundaryEn: "Governs self-introspection tooling and design specs without altering runtime data flow.",
    featureIds: [
      "t559u-feature-map-initiative",
      "t559u-slice-a-mindmap",
      "t559u-slice-b-coverage",
      "t565u-wild-file-scan",
      "cap-feature-dependency-truth",
      "t559u-slice-c-storage-keys",
      "t567u-multi-machine-distributed",
    ],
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

function emptyStateCounts(): Record<FeatureState, number> {
  return { planned: 0, implemented: 0, verified: 0, live: 0 };
}

function summarizeFeatures(features: readonly Feature[]): {
  counts: Record<FeatureState, number>;
  truthCounts: SingleTruthCounts;
  totalFiles: number;
  blockedCount: number;
  unownedCount: number;
} {
  const counts = emptyStateCounts();
  const truthCounts = emptySingleTruthCounts();
  const uniqueFiles = new Set<string>();
  let blockedCount = 0;
  let unownedCount = 0;
  for (const feature of features) {
    counts[feature.state] += 1;
    truthCounts[feature.single_truth.kind] += 1;
    if (feature.blocked) blockedCount += 1;
    if (feature.unowned) unownedCount += 1;
    for (const file of feature.files) {
      if (file) uniqueFiles.add(file);
    }
  }
  return {
    counts,
    truthCounts,
    totalFiles: uniqueFiles.size,
    blockedCount,
    unownedCount,
  };
}

function sortEntityFeatures(features: Feature[]): Feature[] {
  const stateRank: Record<FeatureState, number> = {
    planned: 0,
    implemented: 1,
    verified: 2,
    live: 3,
  };
  return [...features].sort((a, b) => {
    const blockedDiff = (b.blocked ? 1 : 0) - (a.blocked ? 1 : 0);
    if (blockedDiff !== 0) return blockedDiff;
    const domainDiff = (a.kind === "domain" ? 1 : 0) - (b.kind === "domain" ? 1 : 0);
    if (domainDiff !== 0) return domainDiff;
    const filesDiff = b.files.length - a.files.length;
    if (filesDiff !== 0) return filesDiff;
    const rankDiff = stateRank[a.state] - stateRank[b.state];
    if (rankDiff !== 0) return rankDiff;
    return a.id.localeCompare(b.id);
  });
}

function finalizeSymmetry(
  cards: ArchitectureEntityCard[],
  entityById: Record<string, ArchitectureEntityCard>,
): void {
  const upstreamSets = new Map<string, Set<string>>();
  const downstreamSets = new Map<string, Set<string>>();
  const order = new Map<string, number>();

  cards.forEach((card, index) => {
    order.set(card.id, index);
    upstreamSets.set(card.id, new Set());
    downstreamSets.set(card.id, new Set());
  });

  for (const card of cards) {
    for (const upId of card.upstreamEntityIds) {
      if (upId === card.id || !entityById[upId]) continue;
      upstreamSets.get(card.id)!.add(upId);
      downstreamSets.get(upId)!.add(card.id);
    }
    for (const downId of card.downstreamEntityIds) {
      if (downId === card.id || !entityById[downId]) continue;
      downstreamSets.get(card.id)!.add(downId);
      upstreamSets.get(downId)!.add(card.id);
    }
  }

  const byOrder = (a: string, b: string) =>
    (order.get(a) ?? Number.MAX_SAFE_INTEGER) - (order.get(b) ?? Number.MAX_SAFE_INTEGER);

  for (const card of cards) {
    card.upstreamEntityIds = [...(upstreamSets.get(card.id) ?? [])].sort(byOrder);
    card.downstreamEntityIds = [...(downstreamSets.get(card.id) ?? [])].sort(byOrder);
  }
}

function buildCanonicalArchitecture(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  const buckets = new Map<string, Feature[]>();
  for (const spec of CANONICAL_ENTITIES) {
    buckets.set(spec.id, []);
  }

  const directTargetByFeatureId = new Map<string, string>();
  const fallbackTargetByDomainId = new Map<string, string>();
  for (const spec of CANONICAL_ENTITIES) {
    for (const fid of spec.featureIds) {
      directTargetByFeatureId.set(fid, spec.id);
    }
    for (const domId of spec.fallbackDomainIds ?? []) {
      fallbackTargetByDomainId.set(domId, spec.id);
    }
  }

  const byId = new Map<string, Feature>(mission.features.map((f) => [f.id, f]));
  const assignedIds = new Set<string>();
  const domainsWithMatchedChildren = new Set<string>();

  const markAncestorsMatched = (startParent: string | null) => {
    let cursor = startParent;
    const seen = new Set<string>();
    while (cursor && !seen.has(cursor)) {
      seen.add(cursor);
      domainsWithMatchedChildren.add(cursor);
      cursor = byId.get(cursor)?.parent ?? null;
    }
  };

  for (const feature of mission.features) {
    const entityId = directTargetByFeatureId.get(feature.id);
    if (!entityId) continue;
    buckets.get(entityId)!.push(feature);
    assignedIds.add(feature.id);
    markAncestorsMatched(feature.parent);
  }

  // First place all uncatalogued non-domain features (inheriting nearest mapped
  // ancestor, or falling back to engineering foundation) and record their
  // ancestor domains BEFORE evaluating domain container fallbacks.
  for (const feature of mission.features) {
    if (assignedIds.has(feature.id) || feature.kind === "domain") continue;

    let cursor: string | null = feature.parent;
    const seen = new Set<string>([feature.id]);
    let inheritedEntity: string | null = null;
    while (cursor && !seen.has(cursor)) {
      seen.add(cursor);
      const direct = directTargetByFeatureId.get(cursor) ?? fallbackTargetByDomainId.get(cursor);
      if (direct) {
        inheritedEntity = direct;
        break;
      }
      cursor = byId.get(cursor)?.parent ?? null;
    }
    const fallbackEntity = inheritedEntity ?? "entity-foundation-base";
    buckets.get(fallbackEntity)!.push(feature);
    assignedIds.add(feature.id);
    markAncestorsMatched(feature.parent);
  }

  // Only retain a `domain` container itself when none of its descendants exist
  // in the mission, preventing double-counting beside its own children.
  for (const feature of mission.features) {
    if (assignedIds.has(feature.id) || feature.kind !== "domain") continue;
    if (domainsWithMatchedChildren.has(feature.id)) continue;
    const domEntity = fallbackTargetByDomainId.get(feature.id);
    if (domEntity) {
      buckets.get(domEntity)!.push(feature);
      assignedIds.add(feature.id);
    }
  }

  const featureToEntity = new Map<string, string>();
  for (const [entityId, list] of buckets.entries()) {
    for (const feature of list) {
      featureToEntity.set(feature.id, entityId);
    }
  }

  // Augment canonical architectural dependencies with any live cross-entity `blocks` relations.
  const dynamicUpstreams = new Map<string, Set<string>>();
  for (const spec of CANONICAL_ENTITIES) {
    dynamicUpstreams.set(spec.id, new Set(spec.upstreamEntityIds));
  }
  for (const [sourceId, rels] of Object.entries(relationIndex.outgoing)) {
    const sourceEntity = featureToEntity.get(sourceId);
    if (!sourceEntity) continue;
    for (const rel of rels) {
      if (rel.kind !== "blocks") continue;
      const targetEntity = featureToEntity.get(rel.target);
      if (!targetEntity || targetEntity === sourceEntity) continue;
      // `source` blocks `target` -> `sourceEntity` is an upstream prerequisite of `targetEntity`.
      dynamicUpstreams.get(targetEntity)?.add(sourceEntity);
    }
  }

  const entityById: Record<string, ArchitectureEntityCard> = {};
  const allCards: ArchitectureEntityCard[] = [];

  for (const spec of CANONICAL_ENTITIES) {
    const bound = sortEntityFeatures(buckets.get(spec.id) ?? []);
    if (bound.length === 0 && spec.layer === "foundation") {
      continue;
    }
    const stats = summarizeFeatures(bound);
    const card: ArchitectureEntityCard = {
      id: spec.id,
      layer: spec.layer,
      titleZh: spec.titleZh,
      titleEn: spec.titleEn,
      carrierZh: spec.carrierZh,
      carrierEn: spec.carrierEn,
      responsibilityZh: spec.responsibilityZh,
      responsibilityEn: spec.responsibilityEn,
      boundaryZh: spec.boundaryZh,
      boundaryEn: spec.boundaryEn,
      features: bound,
      counts: stats.counts,
      truthCounts: stats.truthCounts,
      totalFeatures: bound.length,
      totalFiles: stats.totalFiles,
      blockedCount: stats.blockedCount,
      unownedCount: stats.unownedCount,
      upstreamEntityIds: [...(dynamicUpstreams.get(spec.id) ?? [])],
      downstreamEntityIds: [],
    };
    entityById[card.id] = card;
    allCards.push(card);
  }

  finalizeSymmetry(allCards, entityById);

  const layers: ArchitectureLayer[] = CANONICAL_LAYERS.map((layerSpec) => ({
    ...layerSpec,
    entities: allCards.filter((card) => card.layer === layerSpec.id),
  })).filter((layer) => layer.entities.length > 0);

  const uniqueFiles = new Set<string>();
  let totalMappedFeatures = 0;
  for (const card of allCards) {
    totalMappedFeatures += card.totalFeatures;
    for (const f of card.features) {
      for (const file of f.files) {
        if (file) uniqueFiles.add(file);
      }
    }
  }

  const runtimeLayers = layers.filter((layer) => layer.id !== "foundation");
  const foundationLayers = layers.filter((layer) => layer.id === "foundation");
  const runtimeEntityCount = runtimeLayers.reduce((sum, l) => sum + l.entities.length, 0);
  const foundationEntityCount = foundationLayers.reduce((sum, l) => sum + l.entities.length, 0);

  return {
    mode: "canonical",
    layers,
    entityById,
    runtimeLayerCount: runtimeLayers.length,
    runtimeEntityCount,
    foundationEntityCount,
    totalMappedFeatures,
    totalFiles: uniqueFiles.size,
  };
}

function collectDescendantFeatures(
  nodeId: string,
  treeNodes: ReturnType<typeof buildFeatureMindMapTree>["nodes"],
): Feature[] {
  const collected: Feature[] = [];
  const stack = [nodeId];
  const seen = new Set<string>();
  while (stack.length > 0) {
    const curId = stack.pop()!;
    if (seen.has(curId)) continue;
    seen.add(curId);
    const node = treeNodes[curId];
    if (!node) continue;
    if (node.feature) {
      collected.push(node.feature);
    }
    for (const childId of node.children) {
      stack.push(childId);
    }
  }
  return collected;
}

function buildGenericArchitecture(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  const tree = buildFeatureMindMapTree(mission, { groupingMode: "auto" });
  const root = tree.nodes[tree.rootId];
  const topIds = root?.children ?? [];

  const featureToEntity = new Map<string, string>();
  const rawEntities: Array<{ id: string; features: Feature[]; titleZh: string; titleEn: string; summaryZh: string; summaryEn: string; kindLabelZh: string; kindLabelEn: string }> = [];

  for (const topId of topIds) {
    const topNode = tree.nodes[topId];
    if (!topNode) continue;
    const allInBranch = collectDescendantFeatures(topId, tree.nodes);
    const topFeature = topNode.feature;
    // If a domain root has children, show the child capabilities cleanly instead of repeating the container.
    const childrenFeatures = allInBranch.filter((f) => f.id !== topFeature?.id);
    const bound =
      topFeature && topFeature.kind === "domain" && childrenFeatures.length > 0
        ? childrenFeatures
        : allInBranch;

    const entityId = `entity:${topId}`;
    for (const f of bound) {
      featureToEntity.set(f.id, entityId);
    }
    if (topFeature) {
      featureToEntity.set(topFeature.id, entityId);
    }

    const titleEn = topFeature?.title ?? topNode.title;
    const titleZh = topFeature?.title_zh ?? titleEn;
    const summaryEn =
      topFeature?.summary ??
      `Owns ${bound.length} mapped capability item${bound.length === 1 ? "" : "s"} in this domain.`;
    const summaryZh =
      topFeature?.summary_zh ??
      topFeature?.summary ??
      `聚合当前域下的 ${bound.length} 项子能力与演进交付状态。`;

    rawEntities.push({
      id: entityId,
      features: sortEntityFeatures(bound),
      titleZh,
      titleEn,
      summaryZh,
      summaryEn,
      kindLabelZh: topFeature ? `模块组 · ${bound.length} 项能力` : `主题分组 · ${bound.length} 项能力`,
      kindLabelEn: topFeature ? `Domain group · ${bound.length} items` : `Topic cluster · ${bound.length} items`,
    });
  }

  const upstreamSets = new Map<string, Set<string>>();
  for (const entry of rawEntities) {
    upstreamSets.set(entry.id, new Set());
  }

  for (const [sourceId, rels] of Object.entries(relationIndex.outgoing)) {
    const sourceEntity = featureToEntity.get(sourceId);
    if (!sourceEntity) continue;
    for (const rel of rels) {
      const targetEntity = featureToEntity.get(rel.target);
      if (!targetEntity || targetEntity === sourceEntity) continue;
      if (rel.kind === "depends_on" || rel.kind === "implements" || rel.kind === "extends" || rel.kind === "documented_by") {
        upstreamSets.get(sourceEntity)?.add(targetEntity);
      } else if (rel.kind === "blocks") {
        upstreamSets.get(targetEntity)?.add(sourceEntity);
      }
    }
  }

  const cards: ArchitectureEntityCard[] = [];
  const entityById: Record<string, ArchitectureEntityCard> = {};
  const uniqueFiles = new Set<string>();
  let totalMappedFeatures = 0;

  for (const entry of rawEntities) {
    const stats = summarizeFeatures(entry.features);
    totalMappedFeatures += entry.features.length;
    for (const f of entry.features) {
      for (const file of f.files) {
        if (file) uniqueFiles.add(file);
      }
    }
    const card: ArchitectureEntityCard = {
      id: entry.id,
      layer: "control",
      titleZh: entry.titleZh,
      titleEn: entry.titleEn,
      carrierZh: entry.kindLabelZh,
      carrierEn: entry.kindLabelEn,
      responsibilityZh: entry.summaryZh,
      responsibilityEn: entry.summaryEn,
      boundaryZh: "与其他领域边界通过能力依赖连线与显式交接点解耦。",
      boundaryEn: "Decoupled from sibling domains via explicit capability dependency contracts.",
      features: entry.features,
      counts: stats.counts,
      truthCounts: stats.truthCounts,
      totalFeatures: entry.features.length,
      totalFiles: stats.totalFiles,
      blockedCount: stats.blockedCount,
      unownedCount: stats.unownedCount,
      upstreamEntityIds: [...(upstreamSets.get(entry.id) ?? [])],
      downstreamEntityIds: [],
    };
    cards.push(card);
    entityById[card.id] = card;
  }

  finalizeSymmetry(cards, entityById);

  const layers: ArchitectureLayer[] =
    cards.length > 0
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

/** Build the layered architecture entities & responsibilities view model for any mission. */
export function buildArchitectureModel(
  mission: FeatureMission,
  relationIndex: RelationIndex,
): ArchitectureModel {
  let canonicalHits = 0;
  for (const feature of mission.features) {
    if (CANONICAL_SIGNATURE_IDS.has(feature.id)) {
      canonicalHits += 1;
    }
  }
  if (canonicalHits >= 3) {
    return buildCanonicalArchitecture(mission, relationIndex);
  }
  return buildGenericArchitecture(mission, relationIndex);
}

/** Semantic highlight role of `entityId` relative to `focusedEntityId`. */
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

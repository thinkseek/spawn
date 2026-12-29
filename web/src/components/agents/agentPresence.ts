import { tr, type Locale } from "../../i18n.ts";

export type AgentPresenceKind =
  | "reading"       // 正在看文件 / Reading
  | "editing"       // 正在写代码 / Writing
  | "running"       // 正在跑命令 / Running
  | "searching"     // 正在查资料 / Searching
  | "thinking"      // 深度思考中 / Thinking
  | "coordinating"  // 协作推进中 / Coordinating
  | "attention"     // 等你拍板   / Needs You
  | "idle"          // 待命休息中 / Standby
  | "offline";      // 未上岗/离线 / Offline

export interface AgentPresence {
  kind: AgentPresenceKind;
  verb: string;
  detail: string;
  target?: string;
  durationHint?: string;
}

export interface AgentPresenceInput {
  bucket?: "attention" | "working" | "queued" | "idle" | "unknown" | "error";
  guardianStatus?: "running" | "idle" | "attention" | "recovering" | "offline";
  summoning?: boolean;
  nodeOnline?: boolean;
  liveAddress?: string | null;
  role?: "supervisor" | "guardian" | "resident" | "worker";
  activity?: string | null;
  screenPreview?: readonly string[] | null;
  sinceMs?: number | null;
}

const BLOCK_ART_RE = /[▐▛█▝▜▀▄▘▗▖▙▟░▒▓]{2,}/;
const BOX_RULE_RE = /[─═│┌┐└┘├┤┬┴┼╭╮╰╯┃━┏┓┗┛┠┨┯┷┿]{3,}/;
const ONLY_CHROME_RE =
  /^[\s▐▛█▝▜▀▄▘▗▖▙▟░▒▓─═│┌┐└┘├┤┬┴┼╭╮╰╯┃━┏┓┗┛■□▪▫❯>$#%λ·•●⏺▸►▶✻✽✶✳✢✷✸✹\-_=~|*]+$/;
const BARE_SHELL_PROMPT_RE = /^[a-z0-9._-]+@[a-z0-9._-]+:[^\s]*[$#%❯>]\s*$/i;
const BARE_HOME_DIR_RE = /^~\/[\w./-]*$/;

const BOILERPLATE_PATTERNS: readonly RegExp[] = [
  /\bclaude\s+code\s+v\d/i,
  /\b(?:opus|sonnet|haiku)\b.*\bapi\s+usage\s+billing\b|\bapi\s+usage\s+billing\b/i,
  /\bantigravity\s+cli\b/i,
  /\benterprise\s+gateway\b/i,
  /\bbypass\s+permissions\s+on\b/i,
  /\bauto\s+mode\s+on\b/i,
  /\?\s*for\s+shortcuts\b/i,
  /shift\+tab\s+to\s+cycle/i,
  /\bupdate\s+installed\b|\brestart\s+to\s+apply\b/i,
  /\btip:\s*use\s+\/btw\b/i,
  /\bliveness\s+(?:check|test)\b|this\s+is\s+a\s+liveness\s+test/i,
  /GUARDIAN_[A-Z0-9_]*_OK/i,
  /\[REDACTED\]/i,
  /<defunct>/i,
  /code\.claude\.com/i,
  /docs\.anthropic\.com/i,
  /\bchangelog\b/i,
  /\bfor\s+details\b/i,
  /\bhttps?:\/\/\S+/i,
  /\bupdate\s+available\b/i,
  /\bnpm\s+install\b/i,
  /\bbrew\s+upgrade\b/i,
  /\bclaude\s+update\b/i,
  /\bwhat's\s+new\b/i,
  /\brelease\s+notes\b/i,
  /\bsyntax\s+theme:/i,
];

const API_ERROR_PATTERNS: readonly RegExp[] = [
  /\bapi\s+error\b/i,
  /\brequest\s+rejected\s*\((?:429|502|503|504|529)\)/i,
  /(?:\bapi\s+error\b|\brequest\s+rejected\b|\bhttp\s+429\b|\bstatus\s+429\b|\(429\)|\b429\s+too\s+many\b|\bquota_exhausted\b|\brate_limit\b).*(?:upstream\s+account\s+quota|quota\s+usage\s+limit)/i,
  /(?:upstream\s+account\s+quota|quota\s+usage\s+limit).*(?:\bapi\s+error\b|\brequest\s+rejected\b|\bhttp\s+429\b|\bstatus\s+429\b|\(429\)|\b429\s+too\s+many\b|\bquota_exhausted\b|\brate_limit\b)/i,
  /\bquota[_\s]+exhausted\b/i,
  /\brate\s+limit\s+exceeded\b/i,
  /\bno\s+eligible\s+upstream\s+account\b/i,
];

const CLI_MODAL_PATTERNS: readonly RegExp[] = [
  /\benter\s+continue\b.*\besc\s+skip\b/i,
  /\bsyntax\s+theme:/i,
  /\bchoose\s+the\s+text\s+style\b/i,
  /\bupdate\s+available\b.*(?:update\s+now|\bskip\b)/i,
  /\byes,\s*i\s+trust\s+this\s+folder\b/i,
  /\bmake\s+auto\s+mode\s+your\s+default\b/i,
];

const ROUTINE_OPS_PATTERNS: readonly RegExp[] = [
  /\back(?:'?d|ed)?\b(?:\s+(?:of\s+message\s+)?#?\d+(?:\s*(?:\(done\)|done|ok))?|\s*\([^)]*\)|\s+done\b)/i,
  /无\s*mutation/i,
  /\bno\s+mutation\b/i,
  /\bno\s+action(?:\s+(?:needed|required|taken))?\b/i,
  /\bM#?\d+\s+active\b.*\bhalted\s*=\s*no\b/i,
  /\bhalted\s*=\s*no\b/i,
  /\bmission\s*#\d+\s+active\s*[;,·.]?\s*no\s+action\b/i,
];

const RAW_SHA_VERSION_PARENS_RE =
  /\s*\((?:(?:[0-9a-f]{7,40}|v\d+\.\d+(?:\.\d+)*)(?:\s*,\s*(?:[0-9a-f]{7,40}|v\d+\.\d+(?:\.\d+)*))*)\)/gi;
const ONLY_SHA_OR_VERSION_RE = /^(?:[0-9a-f]{7,40}|v\d+\.\d+(?:\.\d+)*)[\s.,;:·-]*$/i;

const GENERIC_ACTIVITY_SET = new Set([
  "守护终端已就绪，点击直连",
  "guardian ready — click to attach",
  "守护服务在线，点击打开终端",
  "guardian ready · click to open terminal",
  "尚未启动守护终端，点击一键召唤",
  "idle — click to summon guardian",
  "尚未上岗，点击一键唤醒",
  "standby · click to wake up",
  "守护终端在线，点击直连",
  "guardian live — click to attach",
  "控制面常驻守护在线",
  "control-plane ops guardian live",
  "实时终端待命",
  "live terminal standby",
  "终端执行中",
  "running in terminal",
  "节点未在线，恢复后可召唤",
  "节点离线，恢复后可唤醒",
  "node offline",
  "待命",
  "standby",
  "idle",
]);

const DURATION_VERBS =
  "brewed|cooked|thought|churned|baked|worked|crunched|pondered|simmered|cogitated|saut[eé]ed|stewed|marinated|percolated|ruminated|mused|deliberated|tinkered|crafted|forged|blended|distilled|fermented|roasted|toasted|steeped|noodled|clauded|vibed|whisked|flamb[eé]ed";
const DURATION_SPAN = "(?:\\d+h(?:\\s*\\d+m)?(?:\\s*\\d+s)?|\\d+m(?:\\s*\\d+s)?|\\d+s)";
const DURATION_RE = new RegExp(
  `(?:\\b(?:${DURATION_VERBS})\\s+for\\s+(${DURATION_SPAN})|[\\p{L}-]+\\s+for\\s+(${DURATION_SPAN})\\s*·\\s*done\\b)`,
  "iu",
);
const DURATION_META_TAIL =
  "(?:(?:\\s*[,·]\\s*\\d[\\d,]*\\s+tokens?|\\s*\\(\\d[\\d,]*\\s+tokens?\\))?(?:\\s*·\\s*(?:done\\b[^·]*|\\d+\\s+shells?\\s+still\\s+running))*)[\\s.…]*";
const DURATION_ONLY_RE = new RegExp(
  `^[\\s✻✽✶✳✢✷✸✹·•●⏺▸►▶*]*(?:(?:${DURATION_VERBS})\\s+for\\s+${DURATION_SPAN}${DURATION_META_TAIL}|[\\p{L}-]+\\s+for\\s+${DURATION_SPAN}\\s*·\\s*done\\b.*)$`,
  "iu",
);

const ATTENTION_PATTERNS: readonly RegExp[] = [
  /\bwaiting\s+for\s+permission\b/i,
  /\bneeds_owner\b/i,
  /\bapprove\b/i,
  /\bdo\s+you\s+want\s+to\s+(?:proceed|run|allow|edit|create|delete)\b/i,
  /\ballow\b(?:\s+(?:once|always|this|the|bash|edit|write|read|tool|command|in\s+this\s+session)|\?)/i,
  /\bconfirm\b/i,
  /[\[(]\s*y\s*\/\s*n\s*[\])]/i,
  /允许执行|等待授权|需要确认|是否允许|请确认/,
];

const LEADING_DECOR_RE = /^[\s│┃├└╰╭─━]*[●⏺▸►▶•*✻✽✶✳✢✷✸✹❯>$]\s*/;

const EXPLICIT_TOOL_CALL_RE =
  /^(?:tool:\s*)?(?:(?:Edit|Write|MultiEdit|NotebookEdit|apply_patch|Read|View|list_dir|Bash|Grep|Glob|WebSearch|WebFetch)\s*(?:\(|[·:])|(?:Running\s+|运行[:：]))/i;

function stripDecor(raw: string | undefined): string {
  if (!raw) return "";
  return raw.trim().replace(LEADING_DECOR_RE, "").trim();
}

function stripClaudePrefix(raw: string | undefined): string {
  if (!raw) return "";
  return stripDecor(stripDecor(raw).replace(/^claude:\s*/i, ""));
}

function isBoilerplateLine(raw: string | undefined): boolean {
  const trimmed = raw?.trim() ?? "";
  if (!trimmed) return true;
  if (ONLY_CHROME_RE.test(trimmed)) return true;
  if (BLOCK_ART_RE.test(trimmed)) return true;
  if (BOX_RULE_RE.test(trimmed)) return true;
  if (BARE_SHELL_PROMPT_RE.test(trimmed)) return true;
  if (BARE_HOME_DIR_RE.test(trimmed)) return true;
  return BOILERPLATE_PATTERNS.some((re) => re.test(trimmed));
}

function isGenericActivity(raw: string | undefined): boolean {
  if (!raw) return false;
  return GENERIC_ACTIVITY_SET.has(raw.trim().toLowerCase());
}

const SECRET_INLINE_RE =
  /\b(?:sk-[A-Za-z0-9_-]{8,}|sd1\.[A-Za-z0-9._-]+|spw_[A-Za-z0-9_-]+|gh[pousr]_[A-Za-z0-9]{16,}|AKIA[0-9A-Z]{16})\b|\b(?:token|secret|password|authorization)\s*[:=]\s*\S+/gi;

function redactPresenceText(raw: string): string {
  return raw
    .replace(/\bhttps?:\/\/\S+/gi, "[url]")
    .replace(SECRET_INLINE_RE, "[redacted]")
    .replace(/\s+/g, " ")
    .trim();
}

function truncateText(text: string | undefined, maxLen: number): string {
  if (!text) return "";
  const normalized = text.replace(/\s+/g, " ").trim();
  if (normalized.length <= maxLen) return normalized;
  return `${normalized.slice(0, Math.max(1, maxLen - 1)).trimEnd()}…`;
}

function stripQuotes(raw: string | undefined): string {
  if (!raw) return "";
  return raw.trim().replace(/^["'`]+|["'`]+$/g, "").trim();
}

function shortenFilePath(raw: string | undefined): string | undefined {
  if (!raw) return undefined;
  const firstArg = raw.split(",")[0] ?? raw;
  const cleaned = stripQuotes(firstArg)
    .replace(/[):;]+$/, "")
    .replace(/#L\d+(?:-L?\d+)?$/i, "")
    .replace(/:\d+(?::\d+)?$/, "")
    .trim();
  if (!cleaned) return undefined;
  const normalized = cleaned.replace(/\\/g, "/").replace(/^\.\//, "");
  const segments = normalized.split("/").filter(Boolean);
  if (segments.length === 0) return undefined;
  if (segments.length === 1) return truncateText(segments[0], 30);
  const lastTwo = `${segments[segments.length - 2]}/${segments[segments.length - 1]}`;
  if (lastTwo.length <= 22) return lastTwo;
  return truncateText(segments[segments.length - 1], 30);
}

function extractPathAfterShellFlags(rest: string | undefined): string | undefined {
  if (!rest) return undefined;
  const tokens = rest.trim().split(/\s+/);
  let skipNext = false;
  for (const tok of tokens) {
    if (!tok) continue;
    if (skipNext) {
      skipNext = false;
      continue;
    }
    if (tok === "-n" || tok === "-c" || tok === "-e" || tok === "-f") {
      skipNext = true;
      continue;
    }
    if (tok.startsWith("-")) continue;
    if (/^['"]?\d+(?:,\d+)?[pqd]['"]?$/.test(tok)) continue;
    return shortenFilePath(tok);
  }
  return undefined;
}

function cleanCommand(raw: string | undefined): string | undefined {
  if (!raw) return undefined;
  let cmd = stripQuotes(raw.replace(/\s+/g, " ").trim());
  if (!cmd) return undefined;
  // Strip leading KEY=VALUE env assignments.
  cmd = cmd.replace(/^(?:[A-Z_][A-Z0-9_]*=\S+\s+)+/, "");
  // Strip absolute binary paths like `/home/ckl/.local/share/spawn-rsi/bin/spawn verify` -> `spawn verify`.
  cmd = cmd.replace(/(^|\s)(?:\/[^\s/]+)+\/([A-Za-z0-9_.-]+)(?=\s|$)/g, "$1$2");
  // Strip trailing truncated chaining (`; ...`, `&& …`) and `2>&1` redirection noise.
  cmd = cmd.replace(/\s*(?:;|&&|\|\|)\s*(?:\.{3}|…)\s*$/, "");
  cmd = cmd.replace(/\s*2>&1\b\s*$/, "");
  cmd = cmd.replace(/\s+/g, " ").trim();
  return cmd ? truncateText(cmd, 38) : undefined;
}

function cleanSearchTarget(raw: string | undefined): string | undefined {
  if (!raw) return undefined;
  const firstArg = raw.split(",")[0] ?? raw;
  const tokens = firstArg.trim().split(/\s+/);
  const filtered: string[] = [];
  for (const tok of tokens) {
    if (!tok) continue;
    if (filtered.length === 0 && tok.startsWith("-")) continue;
    filtered.push(tok);
  }
  const joined = stripQuotes(filtered.join(" "));
  return joined ? truncateText(joined, 34) : undefined;
}

function extractDuration(raw: string | undefined): string | undefined {
  if (!raw) return undefined;
  const match = DURATION_RE.exec(raw);
  const span = match?.[1] ?? match?.[2];
  return span ? span.replace(/\s+/g, " ").trim() : undefined;
}

function extractDurationHint(lines: readonly string[]): string | undefined {
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const span = extractDuration(lines[i]);
    if (span) return span;
  }
  return undefined;
}

interface ActiveClassification {
  kind: "editing" | "reading" | "running" | "searching" | "thinking";
  target?: string;
  durationHint?: string;
}

function classifyActiveLine(raw: string | undefined): ActiveClassification | null {
  const line = stripDecor(raw).replace(/^tool:\s*/i, "").trim();
  if (!line) return null;

  // 1. Editing
  const editParen = /^(?:Edit|Write|MultiEdit|NotebookEdit|apply_patch)\s*\(([^)]+)\)?/i.exec(line);
  if (editParen) return { kind: "editing", target: shortenFilePath(editParen[1]) };
  const editDelim = /^(?:Edit|Write|MultiEdit|NotebookEdit|apply_patch)\s*[·:\s]\s*(.+)/i.exec(line);
  if (editDelim) return { kind: "editing", target: shortenFilePath(editDelim[1]) };
  const editVerb = /\b(?:editing|writing)\s+([^\s,;()]+)/i.exec(line);
  if (editVerb) return { kind: "editing", target: shortenFilePath(editVerb[1]) };
  if (/\b(?:MultiEdit|NotebookEdit|apply_patch)\b/i.test(line)) return { kind: "editing" };

  // 2. Reading
  const readParen = /^(?:Read|View|list_dir)\s*\(([^)]+)\)?/i.exec(line);
  if (readParen) return { kind: "reading", target: shortenFilePath(readParen[1]) };
  const readDelim = /^(?:Read|View|list_dir)\s*[·:\s]\s*(.+)/i.exec(line);
  if (readDelim) return { kind: "reading", target: shortenFilePath(readDelim[1]) };
  const shellRead = /^(?:cat|head|tail|sed\s+-n)\s+(.+)/i.exec(line);
  if (shellRead) return { kind: "reading", target: extractPathAfterShellFlags(shellRead[1]) };
  const readVerb = /\b(?:reading|inspecting)\s+([^\s,;()]+)/i.exec(line);
  if (readVerb) return { kind: "reading", target: shortenFilePath(readVerb[1]) };

  // 3. Running
  const bashParen = /^Bash\s*\(([^)]+)\)?/i.exec(line);
  if (bashParen) return { kind: "running", target: cleanCommand(bashParen[1]) };
  const bashDelim = /^Bash\s*[·:\s]\s*(.+)/i.exec(line);
  if (bashDelim) return { kind: "running", target: cleanCommand(bashDelim[1]) };
  const runningPrefix = /^(?:Running|运行[:：])\s*(.+)/i.exec(line);
  if (runningPrefix) return { kind: "running", target: cleanCommand(runningPrefix[1]) };
  const directCmd =
    /^(?:[A-Z_][A-Z0-9_]*=\S+\s+)*(?:(?:\/[^\s/]+)+\/)?(?:cargo|npm|pnpm|node|pytest|git|ssh|spawn)\s+\S.+/i.exec(
      line,
    );
  if (directCmd) return { kind: "running", target: cleanCommand(directCmd[0]) };

  // 4. Searching
  const searchParen = /^(?:Grep|Glob|WebSearch|WebFetch)\s*\(([^)]+)\)?/i.exec(line);
  if (searchParen) return { kind: "searching", target: cleanSearchTarget(searchParen[1]) };
  const searchDelim = /^(?:Grep|Glob|WebSearch|WebFetch)\s*[·:\s]\s*(.+)/i.exec(line);
  if (searchDelim) return { kind: "searching", target: cleanSearchTarget(searchDelim[1]) };
  const shellSearch = /^(?:rg|find|curl)\s+(.+)/i.exec(line);
  if (shellSearch) return { kind: "searching", target: cleanSearchTarget(shellSearch[1]) };
  const searchVerb = /\bsearching\s+(?:for\s+)?(.+)/i.exec(line);
  if (searchVerb) return { kind: "searching", target: cleanSearchTarget(searchVerb[1]) };

  // 5. Thinking
  if (
    /\b(?:thinking|thought\s+for|twisting|brewing|pondering|clauding|cooking|planning)\b|深度思考|思考中|推理中/i.test(
      line,
    )
  ) {
    return { kind: "thinking", durationHint: extractDuration(line) };
  }

  return null;
}

function buildActivePresence(hit: ActiveClassification, locale: Locale): AgentPresence {
  const target = hit.target ? redactPresenceText(hit.target) : undefined;
  switch (hit.kind) {
    case "editing":
      return {
        kind: "editing",
        verb: tr(locale, "正在写代码", "Writing"),
        detail: tr(locale, "修改文件与代码实现", "Editing source files and code"),
        ...(target ? { target } : {}),
      };
    case "reading":
      return {
        kind: "reading",
        verb: tr(locale, "正在看文件", "Reading"),
        detail: tr(locale, "查阅源码与上下文", "Inspecting source files and context"),
        ...(target ? { target } : {}),
      };
    case "running":
      return {
        kind: "running",
        verb: tr(locale, "正在跑命令", "Running"),
        detail: tr(locale, "执行命令与测试验证", "Executing commands and checks"),
        ...(target ? { target } : {}),
      };
    case "searching":
      return {
        kind: "searching",
        verb: tr(locale, "正在查资料", "Searching"),
        detail: tr(locale, "检索代码库与资料", "Searching codebase and references"),
        ...(target ? { target } : {}),
      };
    case "thinking":
      return {
        kind: "thinking",
        verb: tr(locale, "深度思考中", "Thinking"),
        detail: tr(locale, "正在分析问题并推演方案", "Analyzing context and planning next step"),
        ...(hit.durationHint ? { durationHint: hit.durationHint } : {}),
      };
  }
}

function productizeSummaryLine(raw: string | undefined, locale: Locale): string | null {
  const cleaned = stripClaudePrefix(raw);
  if (!cleaned || DURATION_ONLY_RE.test(cleaned)) return null;
  if (EXPLICIT_TOOL_CALL_RE.test(cleaned)) return null;
  if (isGenericActivity(cleaned)) return null;
  if (ROUTINE_OPS_PATTERNS.some((re) => re.test(cleaned))) {
    return tr(locale, "已完成本轮巡检，一切正常", "Latest check complete · all healthy");
  }
  const sanitized = redactPresenceText(
    cleaned
      .replace(RAW_SHA_VERSION_PARENS_RE, "")
      .replace(/\s+/g, " ")
      .replace(/\s+([。，、；：.,;:])/g, "$1")
      .trim(),
  );
  if (!sanitized || ONLY_SHA_OR_VERSION_RE.test(sanitized)) return null;
  return truncateText(sanitized, 72);
}

function findCleanSummaryLine(lines: readonly string[], locale: Locale): string | null {
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const rawLine = lines[i];
    if (!rawLine || /^[❯>$#%]\s*/.test(rawLine.trim())) continue;
    const summary = productizeSummaryLine(rawLine, locale);
    if (summary) return summary;
  }
  return null;
}

function findAttentionLine(candidates: readonly string[]): string | null {
  for (const raw of candidates) {
    const cleaned = stripClaudePrefix(raw);
    if (!cleaned || DURATION_ONLY_RE.test(cleaned)) continue;
    if (ATTENTION_PATTERNS.some((re) => re.test(cleaned))) {
      return truncateText(redactPresenceText(cleaned), 72);
    }
  }
  return null;
}

function findPatternLine(
  candidates: readonly string[],
  patterns: readonly RegExp[],
): string | null {
  for (const raw of candidates) {
    const cleaned = stripClaudePrefix(raw);
    if (!cleaned || DURATION_ONLY_RE.test(cleaned)) continue;
    if (patterns.some((re) => re.test(cleaned))) {
      return truncateText(redactPresenceText(cleaned), 72);
    }
  }
  return null;
}

export function deriveAgentPresence(input: AgentPresenceInput, locale: Locale): AgentPresence {
  const isGuardian = input.role === "guardian" || input.guardianStatus !== undefined;
  const rawActivity = input.activity?.trim() ?? "";
  const cleanActivity =
    rawActivity && !isBoilerplateLine(rawActivity) && !isGenericActivity(rawActivity)
      ? stripDecor(rawActivity)
      : "";
  const cleanActivitySummary = cleanActivity ? productizeSummaryLine(cleanActivity, locale) : null;
  const meaningfulPreview = (input.screenPreview ?? []).filter((line) => !isBoilerplateLine(line));
  const durationHint =
    extractDurationHint(meaningfulPreview) ??
    (cleanActivity ? extractDuration(cleanActivity) : undefined);

  // 1. Offline / unstarted guardian
  if (input.nodeOnline === false || input.guardianStatus === "offline") {
    return {
      kind: "offline",
      verb: tr(locale, "离线", "Offline"),
      detail:
        cleanActivitySummary ??
        tr(locale, "节点暂时离线，等待重新连接", "Node offline · waiting to reconnect"),
    };
  }
  if (isGuardian && !input.liveAddress && !input.summoning) {
    return {
      kind: "offline",
      verb: tr(locale, "未上岗", "Standby"),
      detail: tr(locale, "点击一键唤醒上岗", "Click to wake up on demand"),
    };
  }
  if (input.bucket === "error" && !input.summoning) {
    return {
      kind: "offline",
      verb: tr(locale, "离线", "Offline"),
      detail:
        cleanActivitySummary ??
        tr(locale, "当前离线，点击查看状态", "Currently offline · click to inspect"),
    };
  }

  // 2. Attention (summoning, recovering, explicit attention bucket, or permission/approval prompt)
  if (input.summoning) {
    return {
      kind: "attention",
      verb: tr(locale, "正在唤醒…", "Waking up…"),
      detail: tr(locale, "正在节点上启动守护服务，马上就绪", "Starting node guardian · ready shortly"),
    };
  }
  if (input.guardianStatus === "recovering") {
    const detail =
      cleanActivitySummary ||
      findCleanSummaryLine(meaningfulPreview, locale) ||
      tr(locale, "守护服务正在自动恢复，可点击查看", "Guardian recovering · click to inspect");
    return {
      kind: "attention",
      verb: tr(locale, "恢复中", "Recovering"),
      detail: truncateText(detail, 72),
    };
  }
  if (input.bucket === "unknown") {
    return {
      kind: "idle",
      verb: tr(locale, "状态未知", "Unknown"),
      detail: tr(locale, "进程在线，尚未确认当前回合", "Online, no confirmed turn state"),
    };
  }
  if (input.bucket === "queued") {
    return {
      kind: "coordinating",
      verb: tr(locale, "排队中", "Queued"),
      detail:
        cleanActivitySummary ||
        findCleanSummaryLine(meaningfulPreview, locale) ||
        tr(locale, "任务已入队，等待执行槽位", "Queued and waiting for an execution slot"),
    };
  }
  const rawNewestFirst = [
    ...(cleanActivity ? [cleanActivity] : []),
    ...[...(input.screenPreview ?? [])].reverse().map((line) => stripDecor(line)),
  ]
    .map(redactPresenceText)
    .filter(Boolean);
  const apiErrorLine = findPatternLine(rawNewestFirst, API_ERROR_PATTERNS);
  if (apiErrorLine !== null) {
    return {
      kind: "attention",
      verb: tr(locale, "API 故障", "API Error"),
      detail: apiErrorLine,
    };
  }
  const cliModalLine = findPatternLine(rawNewestFirst, CLI_MODAL_PATTERNS);
  if (cliModalLine !== null) {
    return {
      kind: "attention",
      verb: tr(locale, "等待终端确认", "Terminal Prompt"),
      detail: cliModalLine,
    };
  }
  const newestFirstCandidates = [
    ...(cleanActivity ? [cleanActivity] : []),
    ...[...meaningfulPreview].reverse(),
  ];
  const permissionLine = findAttentionLine(newestFirstCandidates);
  if (input.bucket === "attention" || input.guardianStatus === "attention" || permissionLine !== null) {
    const detail =
      permissionLine ||
      cleanActivitySummary ||
      findCleanSummaryLine(meaningfulPreview, locale) ||
      tr(locale, "等待你的确认或拍板后继续", "Waiting for your confirmation to continue");
    return {
      kind: "attention",
      verb: tr(locale, "等你拍板", "Needs You"),
      detail,
    };
  }

  // 3. Active tool / action extraction
  const isWorking =
    input.bucket === "working" || input.guardianStatus === "running";
  const isIdle = !isWorking && (input.bucket === "idle" || input.guardianStatus === "idle");

  if (isWorking || !isIdle) {
    for (const candidate of newestFirstCandidates) {
      const hit = classifyActiveLine(candidate);
      if (hit) {
        const res = buildActivePresence(hit, locale);
        if (hit.kind === "thinking" && !res.durationHint && durationHint) {
          res.durationHint = durationHint;
        }
        return res;
      }
    }
    if (isWorking) {
      return {
        kind: "coordinating",
        verb: tr(locale, "协作推进中", "Coordinating"),
        detail:
          cleanActivitySummary ||
          findCleanSummaryLine(meaningfulPreview, locale) ||
          tr(locale, "推进任务线与状态同步", "Advancing task pipeline and syncing state"),
      };
    }
  }

  // 4. Idle / Standby
  const lastSummary = findCleanSummaryLine(meaningfulPreview, locale) || cleanActivitySummary;

  return {
    kind: "idle",
    verb: tr(locale, "待命休息中", "Standby"),
    detail:
      lastSummary ??
      (isGuardian
        ? tr(locale, "节点守护正常 · 随时可派活", "Guardian healthy · ready for tasks")
        : tr(locale, "当前空闲 · 等待下一条指令", "Standing by · waiting for next instruction")),
    ...(durationHint ? { durationHint } : {}),
  };
}

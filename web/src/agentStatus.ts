// Closed agent status (`/api/fleet` `status`) wording, moves, and live-screen derivation.
import { tr, type Locale } from "./i18n.ts";
import type { RsiPane } from "./rsi.ts";
import { readObjectOrNull as object, readOptionalNumber as time } from "./wire.ts";

export type Ask =
  | { what: "permission" }
  | { what: "question"; text: string | null }
  | { what: "end_stalled" }
  | { what: "blocked"; reason: string | null };

export type End =
  | { how: "exited"; code: number | null }
  | { how: "killed"; signal: number }
  | { how: "stopped" }
  | { how: "lost" }
  | { how: "never_started" };

export type AgentStatus =
  | { kind: "working"; since_ms: number | null }
  | { kind: "queued"; since_ms: number | null }
  | { kind: "idle"; since_ms: number | null }
  | { kind: "needs_owner"; since_ms: number | null; ask: Ask }
  | { kind: "ended"; at_ms: number | null; end: End }
  | { kind: "unreachable"; since_ms: number | null };

const words = (v: unknown): string | null => (typeof v === "string" && v.trim() !== "" ? v : null);

export function normalizeAsk(value: unknown): Ask | null {
  const ask = object(value);
  if (ask?.what === "permission" || ask?.what === "end_stalled") return { what: ask.what };
  if (ask?.what === "question") return { what: "question", text: words(ask.text) };
  if (ask?.what === "blocked") return { what: "blocked", reason: words(ask.reason) };
  return null;
}

function normalizeEnd(value: unknown): End | null {
  const end = object(value);
  if (end?.how === "exited") return { how: "exited", code: time(end.code) };
  if (end?.how === "killed") {
    const signal = time(end.signal);
    return signal === null ? null : { how: "killed", signal };
  }
  if (end?.how === "stopped" || end?.how === "lost" || end?.how === "never_started")
    return { how: end.how };
  return null;
}

export function normalizeAgentStatus(value: unknown): AgentStatus | null {
  const s = object(value);
  if (!s) return null;
  if (s.kind === "working" || s.kind === "queued" || s.kind === "idle" || s.kind === "unreachable")
    return { kind: s.kind, since_ms: time(s.since_ms) };
  if (s.kind === "needs_owner") {
    const ask = normalizeAsk(s.ask);
    return ask ? { kind: "needs_owner", since_ms: time(s.since_ms), ask } : null;
  }
  if (s.kind === "ended") {
    const end = normalizeEnd(s.end);
    return end ? { kind: "ended", at_ms: time(s.at_ms), end } : null;
  }
  return null;
}

export const statusSince = (status: AgentStatus | null): number | null =>
  status === null ? null : status.kind === "ended" ? status.at_ms : status.since_ms;

export type StatusTone = "success" | "info" | "warning" | "muted";
export interface StatusWords {
  label: string;
  tone: StatusTone;
  reason: string;
  action: string;
}

const offline = (reason: string, action: string, locale: Locale): StatusWords => ({
  label: tr(locale, "离线", "Offline"),
  tone: "muted",
  reason,
  action,
});

function endReason(end: End, locale: Locale): string {
  switch (end.how) {
    case "exited":
      return end.code === null || end.code === 0
        ? tr(locale, "它的引擎已正常退出", "Its engine exited")
        : tr(locale, `它的引擎以退出码 ${end.code} 退出`, `Its engine exited with status ${end.code}`);
    case "killed":
      return tr(locale, `它的引擎被信号 ${end.signal} 终止`, `A signal (${end.signal}) killed its engine`);
    case "stopped":
      return tr(locale, "它被停止了", "It was stopped");
    case "lost":
      return tr(locale, "它的引擎消失了，没有留下退出码", "Its engine disappeared without an exit status");
    case "never_started":
      return tr(locale, "它从未启动", "It never started");
  }
}

export function askWords(ask: Ask, locale: Locale): StatusWords {
  const label = tr(locale, "等你处理", "Needs you");
  if (ask.what === "permission") {
    return {
      label,
      tone: "warning",
      reason: tr(locale, "它的屏幕上开着一个权限确认", "A permission prompt is open on its screen"),
      action: tr(locale, "批准或拒绝", "Approve or deny it"),
    };
  }
  if (ask.what === "question") {
    return {
      label,
      tone: "warning",
      reason: ask.text ?? tr(locale, "它问了你一个问题", "It asked you a question"),
      action: tr(locale, "回答它", "Answer it"),
    };
  }
  if (ask.what === "blocked") {
    return {
      label,
      tone: "warning",
      reason:
        ask.reason ??
        tr(locale, "遇到接口故障或交互确认，已暂停等待处理", "Blocked on an API error or interactive prompt"),
      action: tr(locale, "打开终端排查", "Open terminal to resolve"),
    };
  }
  return {
    label,
    tone: "warning",
    reason: tr(
      locale,
      "它的引擎已停下，但收尾一直失败，工作还挂在工作区里",
      "Its engine stopped but its end keeps failing; its work stays mounted",
    ),
    action: tr(locale, "处理它的工作区", "Settle its work"),
  };
}

const SIMPLE_STATUS: Record<
  "working" | "queued" | "idle",
  { tone: StatusTone; label: [string, string]; reason: [string, string]; action: [string, string] }
> = {
  working: {
    tone: "success",
    label: ["工作中", "Working"],
    reason: [
      "它正在跑一轮、一个工具调用或它自己的后台任务",
      "A turn, a tool call or a job of its own is running",
    ],
    action: ["看它在做什么", "Watch it work"],
  },
  queued: {
    tone: "info",
    label: ["排队中", "Queued"],
    reason: [
      "远端作业已排队，正在等待节点分配",
      "Its remote job is queued, waiting for a node",
    ],
    action: ["查看任务与执行节点", "See the task and node"],
  },
  idle: {
    tone: "info",
    label: ["空闲", "Idle"],
    reason: ["它这一轮已结束，没有待办", "Its turn ended and nothing is pending"],
    action: ["给它安排工作", "Give it work"],
  },
};

export function statusWords(status: AgentStatus | null, locale: Locale): StatusWords {
  if (status === null) {
    return offline(
      tr(locale, "服务器没有给出它的状态", "The server sent no status for it"),
      tr(locale, "刷新页面", "Refresh the page"),
      locale,
    );
  }
  if (status.kind === "working" || status.kind === "queued" || status.kind === "idle") {
    const s = SIMPLE_STATUS[status.kind];
    return {
      label: tr(locale, s.label[0], s.label[1]),
      tone: s.tone,
      reason: tr(locale, s.reason[0], s.reason[1]),
      action: tr(locale, s.action[0], s.action[1]),
    };
  }
  if (status.kind === "needs_owner") return askWords(status.ask, locale);
  if (status.kind === "ended")
    return offline(endReason(status.end, locale), tr(locale, "查看它做过什么", "See what it did"), locale);
  return offline(
    tr(
      locale,
      "近 2 分钟没有 Bridge 确认它的引擎在运行：工厂循环停了、在重启，或断开了",
      "No Bridge has seen its engine run in the last 2 minutes: the factory loop is down, restarting or cut off",
    ),
    tr(locale, "检查工厂循环", "Check the factory loop"),
    locale,
  );
}

export const closedReason = (
  watched: boolean,
  status: AgentStatus | null,
  locale: Locale,
): string | null => (watched ? null : statusWords(status, locale).reason);

export type Move = "restart" | "reassign";
export const MOVES: readonly Move[] = ["restart", "reassign"];
export type CardMoves =
  | { offered: typeof MOVES; why: null }
  | { offered: readonly ["restart"]; why: string }
  | { offered: readonly []; why: string };

export function cardMoves(
  status: AgentStatus | null,
  deliveredTask: { id: number; may_reassign: boolean } | null,
  locale: Locale,
): CardMoves {
  const label = statusWords(status, locale).label;
  if (status?.kind === "unreachable") {
    return {
      offered: [],
      why: tr(
        locale,
        `${label}：没有 Bridge 在看它，重启或改派要等工厂循环恢复`,
        `${label}: no Bridge watches it, so a restart or reassign would wait for the factory loop`,
      ),
    };
  }
  if (deliveredTask === null) {
    return {
      offered: [],
      why: tr(locale, `${label}：没有进行中的任务`, `${label}: no task in progress`),
    };
  }
  if (!deliveredTask.may_reassign) {
    return {
      offered: ["restart"],
      why: tr(
        locale,
        "它的任务所属的任务组已关闭：可以重启，不能改派给别的 Worker",
        "Its mission is closed: it can be restarted, not reassigned to another worker",
      ),
    };
  }
  return { offered: MOVES, why: null };
}

export function moveRefusalWords(
  httpStatus: number | null,
  body: unknown,
  locale: Locale,
): string {
  if (httpStatus === null)
    return tr(locale, "连不上服务器，请稍后再试", "Cannot reach the server; try again shortly");
  if (httpStatus === 401 || httpStatus === 403)
    return tr(locale, "这个页面只读，不能重启或改派", "This page is read-only here: it cannot restart or reassign");
  if (httpStatus === 409) {
    const refused = object(body)?.refused;
    if (refused === "not_movable") {
      return tr(
        locale,
        "现在不能重启或改派：它没有进行中的任务，或它的任务、任务组刚变了；请刷新后再看",
        "It cannot be restarted or reassigned now: it holds no task in progress, or its task or mission just changed; refresh and look again",
      );
    }
    if (refused === "key_used") {
      return tr(
        locale,
        "这次请求已被另一次重启或改派用过，请再点一次",
        "That request was already used for another move; press it again",
      );
    }
    return tr(
      locale,
      "它现在不能重启或改派，请刷新后再看",
      "It cannot be restarted or reassigned now; refresh and look again",
    );
  }
  if (httpStatus >= 500)
    return tr(locale, "服务器暂时处理不了，请稍后再试", "The server cannot do it right now; try again shortly");
  return tr(locale, "服务器没有接受这个请求，请刷新后再试", "The server did not take this request; refresh and try again");
}

export type LiveScreen =
  | { kind: "connecting" }
  | { kind: "live"; text: string }
  | { kind: "snapshot"; text: string; at: number | null }
  | { kind: "elsewhere" };

export function liveScreen(
  pane: RsiPane | null,
  judged: { text: string | null; at: number | null },
): LiveScreen {
  if (pane?.live === true) return { kind: "live", text: pane.text };
  const kept = judged.text !== null && judged.text.trim() !== "" ? judged.text : null;
  if (kept !== null && pane !== null) return { kind: "snapshot", text: kept, at: judged.at };
  return pane === null ? { kind: "connecting" } : { kind: "elsewhere" };
}

export const paneIntervalMs = (pane: RsiPane | null, running: boolean): number =>
  running && pane?.live !== false ? 3_000 : 30_000;

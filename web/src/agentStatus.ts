// An agent's status (`/api/fleet` `status`; crates/spawn-cli/src/serve/
// agent_status.rs): the one closed state every place that shows an agent
// words the same way, and the moves an agent card offers in each state.
// The judge's state (`state`, `judgement`) is its opinion, shown as such
// in the Jev panel, never as the agent's status: only `needs_owner`, a fact
// of the agent's records, reads "waiting for you".
//
// Pure: no runtime imports, so `node --test` loads it as it is
// (test/agentStatus.test.ts).

import { tr, type Locale } from "./i18n.ts";

/** What an agent that needs its owner waits on. */
export type Ask =
  | { what: "permission" }
  /** Its words when the Observer kept them (a `HUMAN:` line); null for an
   * open question tool. */
  | { what: "question"; text: string | null }
  /** Its execution's end kept failing: its work stays mounted until a
   * person settles it. */
  | { what: "end_stalled" };

/** How an agent's latest execution ended. */
export type End =
  | { how: "exited"; code: number | null }
  | { how: "killed"; signal: number }
  | { how: "stopped" }
  /** The Bridge found no runner of its own running it, and no exit status. */
  | { how: "lost"; evidence: string | null }
  | { how: "never_started" };

export type AgentStatus =
  /** A turn runs, a tool call is open, or a job it started runs. */
  | { kind: "working"; since_ms: number | null }
  /** Its turn ended and nothing is pending. */
  | { kind: "idle"; since_ms: number | null }
  /** It waits on its owner, by a fact of its records. */
  | { kind: "needs_owner"; since_ms: number | null; ask: Ask }
  /** No engine runs for it. */
  | { kind: "ended"; at_ms: number | null; end: End }
  /** Recorded running, but no Bridge watches it: nothing can tell whether
   * its engine still runs, and nothing typed reaches it. */
  | { kind: "unreachable"; since_ms: number | null };

export type StatusKind = AgentStatus["kind"];

type JsonObject = Record<string, unknown>;

function object(value: unknown): JsonObject | null {
  return value !== null && typeof value === "object" && !Array.isArray(value) ? (value as JsonObject) : null;
}

function time(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function words(value: unknown): string | null {
  return typeof value === "string" && value.trim() !== "" ? value : null;
}

function normalizeAsk(value: unknown): Ask | null {
  const ask = object(value);
  switch (ask?.what) {
    case "permission":
      return { what: "permission" };
    case "question":
      return { what: "question", text: words(ask.text) };
    case "end_stalled":
      return { what: "end_stalled" };
    default:
      return null;
  }
}

function normalizeEnd(value: unknown): End | null {
  const end = object(value);
  switch (end?.how) {
    case "exited":
      return { how: "exited", code: time(end.code) };
    case "killed": {
      const signal = time(end.signal);
      return signal === null ? null : { how: "killed", signal };
    }
    case "stopped":
      return { how: "stopped" };
    case "lost":
      return { how: "lost", evidence: words(end.evidence) };
    case "never_started":
      return { how: "never_started" };
    default:
      return null;
  }
}

/** The server's `status`, or null when it sent none this page can read. */
export function normalizeAgentStatus(value: unknown): AgentStatus | null {
  const status = object(value);
  if (status === null) return null;
  switch (status.kind) {
    case "working":
    case "idle":
    case "unreachable":
      return { kind: status.kind, since_ms: time(status.since_ms) };
    case "needs_owner": {
      const ask = normalizeAsk(status.ask);
      return ask === null ? null : { kind: "needs_owner", since_ms: time(status.since_ms), ask };
    }
    case "ended": {
      const end = normalizeEnd(status.end);
      return end === null ? null : { kind: "ended", at_ms: time(status.at_ms), end };
    }
    default:
      return null;
  }
}

/** Since when it is in its status: the `since_ms`, or the end's `at_ms`. */
export function statusSince(status: AgentStatus | null): number | null {
  if (status === null) return null;
  return status.kind === "ended" ? status.at_ms : status.since_ms;
}

/** Whether a Bridge watches it and its engine runs: a message typed now
 * reaches it. */
export function reachable(status: AgentStatus | null): boolean {
  return status?.kind === "working" || status?.kind === "idle" || status?.kind === "needs_owner";
}

export type StatusTone = "success" | "info" | "warning" | "muted";

/** A status in words: its one label, its tone, and what more there is to
 * say (null when nothing). */
export interface StatusWords {
  label: string;
  tone: StatusTone;
  detail: string | null;
}

function endWords(end: End, locale: Locale): StatusWords {
  switch (end.how) {
    case "exited":
      return end.code === null || end.code === 0
        ? { label: tr(locale, "已退出", "Exited"), tone: "muted", detail: null }
        : {
            label: tr(locale, `已退出（${end.code}）`, `Exited (${end.code})`),
            tone: "warning",
            detail: tr(locale, `引擎以退出码 ${end.code} 退出`, `The engine exited with status ${end.code}`),
          };
    case "killed":
      return {
        label: tr(locale, `已终止（信号 ${end.signal}）`, `Killed (signal ${end.signal})`),
        tone: "warning",
        detail: tr(locale, `引擎被信号 ${end.signal} 终止`, `A signal (${end.signal}) killed the engine`),
      };
    case "stopped":
      return { label: tr(locale, "已停止", "Stopped"), tone: "muted", detail: null };
    case "lost":
      return {
        label: tr(locale, "引擎已消失", "Engine gone"),
        tone: "warning",
        detail: end.evidence ?? tr(locale, "Bridge 找不到它的终端，也没有退出码", "The Bridge found its terminal gone, with no exit status"),
      };
    case "never_started":
      return { label: tr(locale, "未启动", "Not started"), tone: "muted", detail: null };
  }
}

function askWords(ask: Ask, locale: Locale): StatusWords {
  switch (ask.what) {
    case "permission":
      return {
        label: tr(locale, "等你批准", "Needs your approval"),
        tone: "warning",
        detail: tr(locale, "它的屏幕上开着一个权限确认", "A permission prompt is open on its screen"),
      };
    case "question":
      return { label: tr(locale, "等你回答", "Waiting for your answer"), tone: "warning", detail: ask.text };
    case "end_stalled":
      return {
        label: tr(locale, "等你处理", "Needs you"),
        tone: "warning",
        detail: tr(
          locale,
          "它的执行一直结束不了，工作还挂在工作区里，需要人来处理",
          "Its execution's end keeps failing; its work stays mounted until a person settles it",
        ),
      };
  }
}

/** One status in words, the same everywhere an agent is shown. A page that
 * got no status from its server says so rather than guess. */
export function statusWords(status: AgentStatus | null, locale: Locale): StatusWords {
  if (status === null) {
    return { label: tr(locale, "状态未知", "Status unknown"), tone: "muted", detail: null };
  }
  switch (status.kind) {
    case "working":
      return { label: tr(locale, "工作中", "Working"), tone: "success", detail: null };
    case "idle":
      return { label: tr(locale, "空闲", "Idle"), tone: "muted", detail: null };
    case "needs_owner":
      return askWords(status.ask, locale);
    case "ended":
      return endWords(status.end, locale);
    case "unreachable":
      return {
        label: tr(locale, "失联", "Unreachable"),
        tone: "warning",
        detail: tr(
          locale,
          "没有 Bridge 在看它：工厂循环停了，或它的主机断了。它的引擎是否还在运行无从得知，发给它的消息也送不到。",
          "No Bridge watches it: the factory loop is down or its host is cut off. Nothing can tell whether its engine still runs, and nothing typed reaches it.",
        ),
      };
  }
}

/** A move a person makes on an agent card (`POST /api/sessions/<id>/restart`,
 * `/reassign`). */
export type Move = "restart" | "reassign";

export const MOVES: readonly Move[] = ["restart", "reassign"];

/** The moves an agent card offers, each by the store's own rule, and why
 * not the others, in plain words: both; the restart alone (its mission is
 * closed, so its task may not go to another worker); or none. A move needs
 * a task in progress (`delivered_task`, the one the store would move) and a
 * Bridge to carry it out. */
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
    return { offered: [], why: tr(locale, `${label}：没有进行中的任务`, `${label}: no task in progress`) };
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

/** Why a move was refused, in plain words, never the server's raw text:
 * by the server's closed `refused` kind on a 409, else by the answer's
 * status. `status` is the agent's status as the page shows it. */
export function moveRefusalWords(
  httpStatus: number | null,
  body: unknown,
  status: AgentStatus | null,
  locale: Locale,
): string {
  if (httpStatus === null) return tr(locale, "连不上服务器，请稍后再试", "Cannot reach the server; try again shortly");
  if (httpStatus === 401 || httpStatus === 403) {
    return tr(locale, "这个页面只读，不能重启或改派", "This page is read-only here: it cannot restart or reassign");
  }
  const refused = object(body)?.refused;
  if (httpStatus === 409 && refused === "no_task_to_move") {
    return tr(
      locale,
      `${statusWords(status, locale).label}：没有进行中的任务，无需重启或改派`,
      `${statusWords(status, locale).label}: no task in progress, so there is nothing to restart or reassign`,
    );
  }
  if (httpStatus === 409 && refused === "key_used") {
    return tr(locale, "这次请求已被另一次重启或改派用过，请再点一次", "That request was already used for another move; press it again");
  }
  if (httpStatus === 409) {
    return tr(locale, "它现在不能重启或改派，请刷新后再看", "It cannot be restarted or reassigned now; refresh and look again");
  }
  if (httpStatus >= 500) {
    return tr(locale, "服务器暂时处理不了，请稍后再试", "The server cannot do it right now; try again shortly");
  }
  return tr(locale, "服务器没有接受这个请求，请刷新后再试", "The server did not take this request; refresh and try again");
}

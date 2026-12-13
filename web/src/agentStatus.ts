// An agent's status (`/api/fleet` `status`; crates/spawn-cli/src/serve/
// agent_status.rs): the one closed state every place that shows an agent
// words the same way, and the moves an agent card offers in each state.
// The judge's state (`state`, `judgement`) is its opinion, shown as such
// in the Jev panel, never as the agent's status: only `needs_owner`, a fact
// of the agent's records, reads "Needs you".
//
// A page shows the closed states, each with one plain reason and one next
// action: Working, Queued, Idle, Needs you, Offline. Offline covers `ended`
// and `unreachable`, kept apart in the data (history, recovery) and in the
// reason. Whether a message reaches the agent now is the server's
// `watched` (a Bridge vouches for its engine), never read from the status.
//
// Pure: no runtime imports, so `node --test` loads it as it is
// (test/agentStatus.test.ts).

import { tr, type Locale } from "./i18n.ts";
import type { RsiPane } from "./rsi.ts";
import { readObjectOrNull as object } from "./wire.ts";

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
  | { how: "lost" }
  | { how: "never_started" };

export type AgentStatus =
  /** A turn runs, a tool call is open, or a job it started runs. */
  | { kind: "working"; since_ms: number | null }
  /** A remote job is queued waiting for a node to lease it (#748). */
  | { kind: "queued"; since_ms: number | null }
  /** Its turn ended and nothing is pending. */
  | { kind: "idle"; since_ms: number | null }
  /** It waits on its owner, by a fact of its records. */
  | { kind: "needs_owner"; since_ms: number | null; ask: Ask }
  /** No engine runs for it. */
  | { kind: "ended"; at_ms: number | null; end: End }
  /** Recorded running, but no Bridge watches it: nothing can tell whether
   * its engine still runs, and nothing typed reaches it. */
  | { kind: "unreachable"; since_ms: number | null };

function time(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function words(value: unknown): string | null {
  return typeof value === "string" && value.trim() !== "" ? value : null;
}

export function normalizeAsk(value: unknown): Ask | null {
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
      return { how: "lost" };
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
    case "queued":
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

export type StatusTone = "success" | "info" | "warning" | "muted";

/** A status in words: one of four labels, its tone, its reason in one
 * plain line, and the one thing the owner may do next. */
export interface StatusWords {
  label: string;
  tone: StatusTone;
  reason: string;
  action: string;
}

function offline(reason: string, action: string, locale: Locale): StatusWords {
  return { label: tr(locale, "离线", "Offline"), tone: "muted", reason, action };
}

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
  switch (ask.what) {
    case "permission":
      return {
        label,
        tone: "warning",
        reason: tr(locale, "它的屏幕上开着一个权限确认", "A permission prompt is open on its screen"),
        action: tr(locale, "批准或拒绝", "Approve or deny it"),
      };
    case "question":
      return {
        label,
        tone: "warning",
        reason: ask.text ?? tr(locale, "它问了你一个问题", "It asked you a question"),
        action: tr(locale, "回答它", "Answer it"),
      };
    case "end_stalled":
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
}

/** One status in words, the same everywhere an agent is shown. A page that
 * got no status from its server says so rather than guess. */
export function statusWords(status: AgentStatus | null, locale: Locale): StatusWords {
  if (status === null) {
    return offline(
      tr(locale, "服务器没有给出它的状态", "The server sent no status for it"),
      tr(locale, "刷新页面", "Refresh the page"),
      locale,
    );
  }
  switch (status.kind) {
    case "working":
      return {
        label: tr(locale, "工作中", "Working"),
        tone: "success",
        reason: tr(locale, "它正在跑一轮、一个工具调用或它自己的后台任务", "A turn, a tool call or a job of its own is running"),
        action: tr(locale, "看它在做什么", "Watch it work"),
      };
    case "queued":
      return {
        label: tr(locale, "排队中", "Queued"),
        tone: "info",
        reason: tr(locale, "远端作业已排队，正在等待节点分配", "Its remote job is queued, waiting for a node"),
        action: tr(locale, "查看任务与执行节点", "See the task and node"),
      };
    case "idle":
      return {
        label: tr(locale, "空闲", "Idle"),
        tone: "info",
        reason: tr(locale, "它这一轮已结束，没有待办", "Its turn ended and nothing is pending"),
        action: tr(locale, "给它安排工作", "Give it work"),
      };
    case "needs_owner":
      return askWords(status.ask, locale);
    case "ended":
      return offline(endReason(status.end, locale), tr(locale, "查看它做过什么", "See what it did"), locale);
    case "unreachable":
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
}

/** Why nothing typed (a message, a key) reaches the agent now, or null
 * when something does: only while a Bridge vouches for its live execution
 * (the server's `watched`), whatever its status says. A stalled end, an
 * ended or unreachable agent is never watched. */
export function closedReason(watched: boolean, status: AgentStatus | null, locale: Locale): string | null {
  return watched ? null : statusWords(status, locale).reason;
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
 * status. */
export function moveRefusalWords(httpStatus: number | null, body: unknown, locale: Locale): string {
  if (httpStatus === null) return tr(locale, "连不上服务器，请稍后再试", "Cannot reach the server; try again shortly");
  if (httpStatus === 401 || httpStatus === 403) {
    return tr(locale, "这个页面只读，不能重启或改派", "This page is read-only here: it cannot restart or reassign");
  }
  const refused = object(body)?.refused;
  if (httpStatus === 409 && refused === "not_movable") {
    return tr(
      locale,
      "现在不能重启或改派：它没有进行中的任务，或它的任务、任务组刚变了；请刷新后再看",
      "It cannot be restarted or reassigned now: it holds no task in progress, or its task or mission just changed; refresh and look again",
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

/** What an agent's screen card shows in its "live" view: the pane now, or,
 * when this host cannot read the pane (the agent runs on another host),
 * the screen its latest judgement kept, or a short note that the screen is
 * elsewhere. `connecting` until the first answer. */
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
  if (pane === null) return { kind: "connecting" };
  return { kind: "elsewhere" };
}

/** How often to read an agent's pane: every 3 s while it is readable here
 * and the agent runs; every 30 s once this host answered that it cannot
 * read it, or the agent has stopped (either may change, rarely). */
export function paneIntervalMs(pane: RsiPane | null, running: boolean): number {
  return running && pane?.live !== false ? 3_000 : 30_000;
}
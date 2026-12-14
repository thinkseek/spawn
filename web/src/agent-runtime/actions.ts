// One-click TUI choices, guarded send actions, and serialized action dispatch.
import type { SessionRole } from "../token.ts";
import { UTF8_ENCODER } from "./constants.ts";
import { normalizeKeyChord } from "./keychord.ts";
import { type SendPolicyMode } from "./queue.ts";
import {
  PLAIN_TEXT_GUARDED_MSG,
  evaluateActionCapabilities,
  guardRefusal,
  withStaleGuard,
  type ActionCapabilities,
  type BuildRefusal,
} from "./snapshot.ts";
import type { SendPolicy, TuiAction, TuiChoice, TuiSnapshot } from "./types.ts";

export const CHOICE_FOOTER_PREFIX = "Select with numbers [";
export const CHOICE_FOOTER_SUFFIX = "]. Then Enter to submit or Escape to cancel:";
export const CHOICE_CANCEL_HINT = "Esc to cancel";
export const CHOICE_CANCEL_HINT_MAX_LEN = 80;

export interface ChoiceFooterRange {
  lo: number;
  hi: number;
}

export function parseChoiceFooterRange(line: string): ChoiceFooterRange | null {
  const trimmed = line.trim();
  if (!trimmed.startsWith(CHOICE_FOOTER_PREFIX)) return null;
  const rest = trimmed.slice(CHOICE_FOOTER_PREFIX.length);
  const end = rest.indexOf(CHOICE_FOOTER_SUFFIX);
  if (end < 0) return null;
  const after = rest.slice(end + CHOICE_FOOTER_SUFFIX.length).trim();
  if (after.length > 0 && !after.includes(CHOICE_CANCEL_HINT)) return null;
  const m = /^(\d+)\s*-\s*(\d+)$/.exec(rest.slice(0, end).trim());
  if (!m) return null;
  const lo = Number(m[1]),
    hi = Number(m[2]);
  return Number.isInteger(lo) && Number.isInteger(hi) && lo >= 1 && hi >= lo ? { lo, hi } : null;
}

export function choiceFooterRange(lines: readonly string[]): ChoiceFooterRange | null {
  const nonEmpty = lines.map((l) => l.trim()).filter(Boolean);
  if (!nonEmpty.length) return null;
  const last = nonEmpty[nonEmpty.length - 1];
  const direct = parseChoiceFooterRange(last);
  if (direct) return direct;
  if (
    nonEmpty.length >= 2 &&
    last.includes(CHOICE_CANCEL_HINT) &&
    UTF8_ENCODER.encode(last).length <= CHOICE_CANCEL_HINT_MAX_LEN
  ) {
    return parseChoiceFooterRange(nonEmpty[nonEmpty.length - 2]);
  }
  return null;
}

export function choiceClickChords(snapshot: TuiSnapshot, target: TuiChoice): string[] | null {
  if (snapshot.agent_status !== "blocked" && !snapshot.blocker_visible) return null;
  const matches = snapshot.choices.filter(
    (c) =>
      c.line_index === target.line_index && c.index === target.index && c.label === target.label,
  );
  if (matches.length !== 1) return null;
  const resolved = matches[0],
    idx = resolved.index;
  if (idx === null || !Number.isInteger(idx) || idx < 1 || idx > 9) return null;
  if (snapshot.choices.filter((c) => c.index === idx).length !== 1) return null;

  const footer = choiceFooterRange(snapshot.plain_lines);
  if (footer) return idx >= footer.lo && idx <= footer.hi ? [String(idx), "enter"] : null;

  const numbered = snapshot.choices.filter(
    (c): c is TuiChoice & { index: number } =>
      typeof c.index === "number" && Number.isInteger(c.index) && c.index >= 1 && c.index <= 9,
  );
  if (numbered.length < 2 || numbered.length !== snapshot.choices.length) return null;
  const ordered = [...numbered].sort((a, b) => a.line_index - b.line_index);
  const ok = ordered.every(
    (c, p) =>
      c.index === p + 1 &&
      (p === 0 ||
        (c.line_index > ordered[p - 1].line_index &&
          c.line_index - ordered[p - 1].line_index <= 3)),
  );
  if (!ok) return null;
  const anchors = ordered.filter((c) => c.selected);
  if (anchors.length !== 1) return null;
  const delta =
    ordered.indexOf(resolved as TuiChoice & { index: number }) - ordered.indexOf(anchors[0]);
  if (delta === 0) return ["enter"];
  return [...Array.from({ length: Math.abs(delta) }, () => (delta > 0 ? "down" : "up")), "enter"];
}

export function pinnedGuardRefusal(
  capabilities: ActionCapabilities,
  clickedGuard: string | null,
  changedMessage: string,
): BuildRefusal | null {
  if (
    clickedGuard !== null &&
    capabilities.guarded.allowed &&
    capabilities.guarded.guard === clickedGuard
  )
    return null;
  if (!capabilities.guarded.allowed && capabilities.guarded.reason === "stale_after_action") {
    return guardRefusal(capabilities.guarded);
  }
  return { ok: false, message: changedMessage };
}

export function buildSendTextAction(params: {
  text: string;
  mode: SendPolicyMode;
  waitTimeoutMs?: number;
  capabilities: ActionCapabilities;
}): { ok: true; action: TuiAction } | BuildRefusal {
  if (!params.capabilities.canMutate) {
    return {
      ok: false,
      message:
        params.capabilities.readOnlyReason ??
        (params.capabilities.terminalExited ? "终端已退出，不能发送文本" : "终端尚未就绪"),
    };
  }
  if (!params.text.length) return { ok: false, message: "输入内容不能为空" };
  if (
    params.waitTimeoutMs !== undefined &&
    (!Number.isInteger(params.waitTimeoutMs) ||
      params.waitTimeoutMs < 1 ||
      params.waitTimeoutMs > 120_000)
  ) {
    return { ok: false, message: "等待超时需在 1..=120000 ms 之间" };
  }
  let policy: SendPolicy;
  if (
    params.mode === "only_if_guard" ||
    params.mode === "only_if_guard_idle" ||
    params.mode === "only_if_guard_working"
  ) {
    if (!params.capabilities.guarded.allowed) return guardRefusal(params.capabilities.guarded);
    const expected_guard = params.capabilities.guarded.guard;
    policy =
      params.mode === "only_if_guard"
        ? { kind: "only_if", expected_guard }
        : {
            kind: "only_if",
            expected_guard,
            status: params.mode === "only_if_guard_idle" ? "idle" : "working",
          };
  } else {
    policy = { kind: params.mode };
  }
  return {
    ok: true,
    action:
      params.waitTimeoutMs !== undefined
        ? { action: "send_text", text: params.text, policy, wait_timeout_ms: params.waitTimeoutMs }
        : { action: "send_text", text: params.text, policy },
  };
}

export function buildSendKeysAction(params: {
  keys: string[];
  useGuard: boolean;
  capabilities: ActionCapabilities;
}): { ok: true; action: TuiAction } | BuildRefusal {
  if (!params.capabilities.canMutate) {
    return {
      ok: false,
      message:
        params.capabilities.readOnlyReason ??
        (params.capabilities.terminalExited ? "终端已退出，不能发送按键" : "终端尚未就绪"),
    };
  }
  if (!params.keys.length) return { ok: false, message: "至少需要一个按键规范" };
  const keys: string[] = [];
  for (const rawKey of params.keys) {
    const chord = normalizeKeyChord(rawKey);
    if (!chord) return { ok: false, message: `无效的按键规范：${rawKey}` };
    keys.push(chord);
  }
  if (params.useGuard) {
    if (!params.capabilities.guarded.allowed) return guardRefusal(params.capabilities.guarded);
    return {
      ok: true,
      action: { action: "send_keys", keys, expected_guard: params.capabilities.guarded.guard },
    };
  }
  if (!params.capabilities.selectionObservable)
    return { ok: false, message: PLAIN_TEXT_GUARDED_MSG };
  return { ok: true, action: { action: "send_keys", keys } };
}

export type ActionChain = <T>(task: () => Promise<T>) => Promise<T>;

export function createActionChain(): ActionChain {
  let tail: Promise<unknown> = Promise.resolve();
  return (task) => {
    const run = tail.then(task);
    tail = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  };
}

export interface SerializedActionPorts {
  serialized: ActionChain;
  post(address: string, action: TuiAction): Promise<boolean>;
  refresh(address: string): Promise<boolean>;
}

export function dispatchSerializedAction(
  ports: SerializedActionPorts,
  address: string,
  bind: () => TuiAction | null,
  taken: () => void = () => undefined,
): Promise<boolean> {
  return ports.serialized(async () => {
    const action = bind();
    if (!action) return false;
    const sent = await ports.post(address, action);
    if (sent) taken();
    await ports.refresh(address).catch(() => false);
    return sent;
  });
}

export interface LatestSnapshot {
  address: string;
  snapshot: TuiSnapshot;
  seq: number;
}

export const isStaleSnapshotFetch = (
  held: LatestSnapshot | null,
  address: string,
  seq: number,
): boolean => held !== null && held.address === address && held.seq > seq;

export const snapshotPredatesAction = (held: LatestSnapshot, answeredSeq: number): boolean =>
  held.seq <= answeredSeq;

export function capabilitiesOfLatestSnapshot(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  latest: LatestSnapshot | null,
  address: string,
  answeredSeq: number,
): ActionCapabilities {
  const held = latest?.address === address ? latest : null;
  const capabilities = evaluateActionCapabilities(
    role,
    serverReadOnlyRefused,
    held ? { kind: "ready", address, snapshot: held.snapshot, capturedAtMs: 0 } : { kind: "idle" },
    address,
  );
  return held && snapshotPredatesAction(held, answeredSeq)
    ? withStaleGuard(capabilities)
    : capabilities;
}

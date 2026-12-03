// One-click TUI choices, guarded send actions, and serialized action
// dispatch.

import type { SessionRole } from "../token.ts";
import { UTF8_ENCODER } from "./constants.ts";
import { normalizeKeyChord } from "./keychord.ts";
import { isGuardedPolicyMode, type SendPolicyMode } from "./queue.ts";
import {
  PLAIN_TEXT_GUARDED_MSG,
  evaluateActionCapabilities,
  guardRefusal,
  withStaleGuard,
  type ActionCapabilities,
  type BuildRefusal,
} from "./snapshot.ts";
import type { SendPolicy, TuiAction, TuiChoice, TuiSnapshot } from "./types.ts";

// ---------------------------------------------------------------------------
// One-click TUI choices: the chord sequence that activates a rendered choice
// ---------------------------------------------------------------------------

/**
 * The choice footer grammar emitted by `crates/spawn-core/src/screen.rs`
 * (`choice_footer`):
 *   `Select with numbers [<lo>-<hi>]. Then Enter to submit or Escape to cancel:`
 * optionally followed by a short (`<= 80` chars) line containing
 * `Esc to cancel`. The web parser mirrors the Rust grammar exactly so the
 * click chords match what the TUI actually expects.
 */
export const CHOICE_FOOTER_PREFIX = "Select with numbers [";
export const CHOICE_FOOTER_SUFFIX = "]. Then Enter to submit or Escape to cancel:";
export const CHOICE_CANCEL_HINT = "Esc to cancel";
export const CHOICE_CANCEL_HINT_MAX_LEN = 80;

export interface ChoiceFooterRange {
  lo: number;
  hi: number;
}

/** Parse the numeric range out of one footer line. Returns null unless the
 * line matches the fixed footer grammar with a valid `lo-hi` range and no
 * trailing text other than an optional cancel hint. */
export function parseChoiceFooterRange(line: string): ChoiceFooterRange | null {
  const trimmed = line.trim();
  if (!trimmed.startsWith(CHOICE_FOOTER_PREFIX)) return null;
  const rest = trimmed.slice(CHOICE_FOOTER_PREFIX.length);
  const end = rest.indexOf(CHOICE_FOOTER_SUFFIX);
  if (end < 0) return null;
  const rangeText = rest.slice(0, end).trim();
  const after = rest.slice(end + CHOICE_FOOTER_SUFFIX.length).trim();
  if (after.length > 0 && !after.includes(CHOICE_CANCEL_HINT)) return null;
  const match = /^(\d+)\s*-\s*(\d+)$/.exec(rangeText);
  if (match === null) return null;
  const lo = Number(match[1]);
  const hi = Number(match[2]);
  if (!Number.isInteger(lo) || !Number.isInteger(hi) || lo < 1 || hi < lo) {
    return null;
  }
  return { lo, hi };
}

/** Find the active choice footer range in the snapshot's trailing non-empty
 * plain lines, including the two-line form where a short `Esc to cancel`
 * hint sits below the footer. Mirrors `choice_footer` in screen.rs. */
export function choiceFooterRange(lines: readonly string[]): ChoiceFooterRange | null {
  const nonEmpty = lines.map((line) => line.trim()).filter((line) => line.length > 0);
  if (nonEmpty.length === 0) return null;
  const last = nonEmpty[nonEmpty.length - 1];
  const direct = parseChoiceFooterRange(last);
  if (direct !== null) return direct;
  if (nonEmpty.length >= 2) {
    const hint = last;
    // Rust's `choice_footer` checks `hint.len() <= 80`, and `str::len` is
    // UTF-8 BYTE length; JS `string.length` counts UTF-16 units and would
    // admit a multibyte hint far over the byte budget.
    if (
      hint.includes(CHOICE_CANCEL_HINT) &&
      UTF8_ENCODER.encode(hint).length <= CHOICE_CANCEL_HINT_MAX_LEN
    ) {
      const above = parseChoiceFooterRange(nonEmpty[nonEmpty.length - 2]);
      if (above !== null) return above;
    }
  }
  return null;
}

/**
 * The guarded key chord sequence that activates one rendered TUI choice when
 * the operator clicks it, resolved against the exact snapshot on show.
 *
 * The result is `null` whenever a click-derived sequence would be unsound;
 * the caller then disables the choice or surfaces guidance to the Keys /
 * Take over drawer. The rules, in order:
 *
 * 1. An active prompt is required (`agent_status === "blocked"` or
 *    `blocker_visible`); a menu-shaped snapshot that is not a prompt must not
 *    be answered by a click.
 * 2. The target must resolve to exactly one snapshot choice by the exact
 *    `(line_index, index, label)` identity triple — zero or several matches
 *    means the click belongs to a stale or ambiguous menu.
 * 3. The target's numeric index must be an integer in `1..=9` (the only
 *    numeric hotkeys the Rust parser emits) and unique among the snapshot's
 *    choices. Unnumbered rows are glyph-only selection rows the parser emits
 *    without a number; arrow-walking them by index is unsound, so they are
 *    rejected.
 * 4. Case A — an explicit digit+Enter footer with a `[<lo>-<hi>]` range is
 *    authoritative for the whole pane: a target inside it returns
 *    `[String(index), "enter"]`; a target outside it (for example a stray
 *    `3.` transcript row above a live `[1-2]` footer) returns `null` at once
 *    and never falls through to the arrow heuristic.
 * 5. Case B — otherwise, when the choices are ONE clean contiguous menu in
 *    line (parse) order: every choice is numbered (no mixed glyph-only
 *    rows), the indices are exactly `1..=N` in ascending `line_index` order
 *    (pane-wide numbering such as `[3,1,2]` fails closed), adjacent rows
 *    are within three line rows of each other (wrapped description lines
 *    allowed; a transcript/menu gap rejected), and exactly one
 *    `selected` anchor exists. Walk Up/Down by the positional delta in
 *    that line order and confirm with Enter.
 * 6. Otherwise `null` (a disabled/unavailable choice; the tooltip guides the
 *    operator to the Keys / Take over drawer).
 */
export function choiceClickChords(
  snapshot: TuiSnapshot,
  target: TuiChoice,
): string[] | null {
  if (snapshot.agent_status !== "blocked" && !snapshot.blocker_visible) {
    return null;
  }

  const matches = snapshot.choices.filter(
    (choice) =>
      choice.line_index === target.line_index &&
      choice.index === target.index &&
      choice.label === target.label,
  );
  if (matches.length !== 1) return null;
  const resolved = matches[0];

  const targetIndex = resolved.index;
  if (
    targetIndex === null ||
    !Number.isInteger(targetIndex) ||
    targetIndex < 1 ||
    targetIndex > 9
  ) {
    return null;
  }
  // A duplicated hotkey number makes the digit ambiguous; never guess.
  if (snapshot.choices.filter((choice) => choice.index === targetIndex).length !== 1) {
    return null;
  }

  // Case A: the footer's explicit range governs the pane. A non-null footer
  // is a complete answer grammar, so an out-of-range target fails closed
  // instead of being re-interpreted by the arrow-walk heuristic.
  const footer = choiceFooterRange(snapshot.plain_lines);
  if (footer !== null) {
    return targetIndex >= footer.lo && targetIndex <= footer.hi
      ? [String(targetIndex), "enter"]
      : null;
  }

  // Case B: a single clean contiguous numbered menu in line order.
  const numbered = snapshot.choices.filter(
    (choice): choice is TuiChoice & { index: number } =>
      typeof choice.index === "number" &&
      Number.isInteger(choice.index) &&
      choice.index >= 1 &&
      choice.index <= 9,
  );
  if (numbered.length < 2 || numbered.length !== snapshot.choices.length) {
    // Fewer than two hotkeys, or unnumbered glyph-only rows mixed in: the
    // row walk would cross rows the numbering does not describe.
    return null;
  }
  // Order by the snapshot's parse order (line_index), never by the numeric
  // index: pane-wide numbering can arrive as [3, 1, 2] in screen order.
  const ordered = [...numbered].sort((a, b) => a.line_index - b.line_index);
  const oneToNInLineOrder = ordered.every((choice, pos) => choice.index === pos + 1);
  const contiguousLineBlock = ordered.every(
    (choice, pos) =>
      pos === 0 ||
      (choice.line_index > ordered[pos - 1].line_index &&
        choice.line_index - ordered[pos - 1].line_index <= 3),
  );
  if (!oneToNInLineOrder || !contiguousLineBlock) {
    return null;
  }
  const anchors = ordered.filter((choice) => choice.selected);
  if (anchors.length !== 1) {
    return null;
  }
  const anchor = anchors[0];
  // Identity findIndex: `resolved`/`anchor` are the exact objects from the
  // filtered arrays, and avoids the `index: number | null` vs `number`
  // mismatch that `Array.indexOf`'s parameter type would reject.
  const resolvedPos = ordered.findIndex((choice) => choice === resolved);
  const anchorPos = ordered.findIndex((choice) => choice === anchor);
  const delta = resolvedPos - anchorPos;
  if (delta === 0) return ["enter"];
  const stepKey = delta > 0 ? "down" : "up";
  return [...Array.from({ length: Math.abs(delta) }, () => stepKey), "enter"];
}

/**
 * Click-time guard pin for a screen-bound action. The handler captures the
 * guard of the snapshot on show (`clickedGuard`) before the serialized action
 * chain reaches its turn; the builder calls this with the capabilities bound
 * to the newest snapshot at link time. Returns a {@link BuildRefusal} when the
 * action must not leave (guard missing, withheld as stale, or changed to a
 * later screen), or `null` when the pinned guard is still the live one. The
 * stale-after-action refusal keeps its `staleGuard` marker so the view shows
 * the standard stale-guard banner; every other mismatch is a plain failed
 * action with the caller's "screen changed" message — never a downgrade to an
 * ungated send.
 */
export function pinnedGuardRefusal(
  capabilities: ActionCapabilities,
  clickedGuard: string | null,
  changedMessage: string,
): BuildRefusal | null {
  if (
    clickedGuard !== null &&
    capabilities.guarded.allowed &&
    capabilities.guarded.guard === clickedGuard
  ) {
    return null;
  }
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
        (params.capabilities.terminalExited
          ? "终端已退出，不能发送文本"
          : "终端尚未就绪"),
    };
  }
  if (params.text.length === 0) {
    return { ok: false, message: "输入内容不能为空" };
  }
  if (
    params.waitTimeoutMs !== undefined &&
    (!Number.isInteger(params.waitTimeoutMs) ||
      params.waitTimeoutMs < 1 ||
      params.waitTimeoutMs > 120_000)
  ) {
    return { ok: false, message: "等待超时需在 1..=120000 ms 之间" };
  }

  let policy: SendPolicy;
  if (isGuardedPolicyMode(params.mode)) {
    if (!params.capabilities.guarded.allowed) {
      return guardRefusal(params.capabilities.guarded);
    }
    const guard = params.capabilities.guarded.guard;
    if (params.mode === "only_if_guard") {
      policy = { kind: "only_if", expected_guard: guard };
    } else if (params.mode === "only_if_guard_idle") {
      policy = { kind: "only_if", expected_guard: guard, status: "idle" };
    } else {
      policy = { kind: "only_if", expected_guard: guard, status: "working" };
    }
  } else if (params.mode === "when_unblocked") {
    policy = { kind: "when_unblocked" };
  } else if (params.mode === "force_even_if_blocked") {
    policy = { kind: "force_even_if_blocked" };
  } else if (params.mode === "only_if_idle") {
    policy = { kind: "only_if_idle" };
  } else {
    policy = { kind: "only_if_working" };
  }

  const action: TuiAction =
    params.waitTimeoutMs !== undefined
      ? {
          action: "send_text",
          text: params.text,
          policy,
          wait_timeout_ms: params.waitTimeoutMs,
        }
      : {
          action: "send_text",
          text: params.text,
          policy,
        };
  return { ok: true, action };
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
        (params.capabilities.terminalExited
          ? "终端已退出，不能发送按键"
          : "终端尚未就绪"),
    };
  }
  if (params.keys.length === 0) {
    return { ok: false, message: "至少需要一个按键规范" };
  }
  const normalized: string[] = [];
  for (const rawKey of params.keys) {
    const chord = normalizeKeyChord(rawKey);
    if (!chord) {
      return { ok: false, message: `无效的按键规范：${rawKey}` };
    }
    normalized.push(chord);
  }
  if (params.useGuard) {
    if (!params.capabilities.guarded.allowed) {
      return guardRefusal(params.capabilities.guarded);
    }
    return {
      ok: true,
      action: {
        action: "send_keys",
        keys: normalized,
        expected_guard: params.capabilities.guarded.guard,
      },
    };
  }
  if (!params.capabilities.selectionObservable) {
    return { ok: false, message: PLAIN_TEXT_GUARDED_MSG };
  }
  return {
    ok: true,
    action: {
      action: "send_keys",
      keys: normalized,
    },
  };
}

// ---------------------------------------------------------------------------
// Serialized actions: every TuiAction of one console view waits in one line
// ---------------------------------------------------------------------------

/** Runs tasks one at a time, in the order they were handed over. A task starts
 * only when the one before it has settled, whether it resolved or rejected. */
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
  /** Send one action; true when the terminal took it. Rejects when the request
   * got no answer at all (an abort, a thrown network error). */
  post(address: string, action: TuiAction): Promise<boolean>;
  /** Reload the screen an answered action left behind; true when a snapshot
   * arrived. What it stores is what the next action binds its guard to. */
  refresh(address: string): Promise<boolean>;
}

/** A composer action: bound, sent, then its screen reloaded, as one link of
 * the chain. Resolves true when the terminal took it.
 *
 * `bind` runs when the link's turn comes, in the same synchronous run that
 * starts the request, and only once every action queued earlier has settled
 * with its reload: a guarded action carries the guard of the screen those
 * actions left, not the one on show at the click. `bind` returns null for an
 * action that is no longer wanted or cannot be built; nothing is sent then.
 *
 * `taken` runs the moment the terminal has taken the action, before the
 * reload: what the action consumed (a draft) is released then, not after a
 * reload of unknown length.
 *
 * Whatever waits behind this link (a Direct Keyboard batch above all) starts
 * only after the reload, so it binds to the guard this action left behind. */
export function dispatchSerializedAction(
  ports: SerializedActionPorts,
  address: string,
  bind: () => TuiAction | null,
  taken: () => void = () => undefined,
): Promise<boolean> {
  return ports.serialized(async () => {
    const action = bind();
    if (action === null) return false;
    const sent = await ports.post(address, action);
    if (sent) taken();
    await ports.refresh(address).catch(() => false);
    return sent;
  });
}

/** The newest snapshot a view holds for one terminal. `seq` numbers the
 * fetches in the order they started. */
export interface LatestSnapshot {
  address: string;
  snapshot: TuiSnapshot;
  seq: number;
}

/** True when the answer of fetch number `seq` must not replace `held`: a fetch
 * that started later has already landed, so this answer shows an older screen.
 * Without this, a slow poll that began before an action could put the guard
 * from before that action back after the action's own reload. */
export function isStaleSnapshotFetch(
  held: LatestSnapshot | null,
  address: string,
  seq: number,
): boolean {
  return held !== null && held.address === address && held.seq > seq;
}

/** True when `held` may show the screen from before an action: `answeredSeq`
 * numbers the newest fetch that had started when the newest action aimed at
 * the terminal got its answer (0: no action yet), and `held` came from that
 * fetch or an earlier one. Only a fetch that started after the answer shows
 * the screen the action left; a reload that failed leaves `held` as it was. */
export function snapshotPredatesAction(held: LatestSnapshot, answeredSeq: number): boolean {
  return held.seq <= answeredSeq;
}

/** Capabilities of the newest snapshot held for `address`: what an action sent
 * right now would be bound to.
 *
 * A snapshot that predates the newest answered action (`answeredSeq`, see
 * `snapshotPredatesAction`) still says what the terminal is, so an action
 * that reads no screen (an interrupt, an unguarded send) goes out as before.
 * Its guard is the one from before the action: nothing guarded is bound to
 * it, and the guarded builders fail closed with the reason. */
export function capabilitiesOfLatestSnapshot(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  latest: LatestSnapshot | null,
  address: string,
  answeredSeq: number,
): ActionCapabilities {
  const held = latest !== null && latest.address === address ? latest : null;
  const capabilities = evaluateActionCapabilities(
    role,
    serverReadOnlyRefused,
    held !== null
      ? { kind: "ready", address, snapshot: held.snapshot, capturedAtMs: 0 }
      : { kind: "idle" },
    address,
  );
  return held !== null && snapshotPredatesAction(held, answeredSeq)
    ? withStaleGuard(capabilities)
    : capabilities;
}

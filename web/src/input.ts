// Rules and command-tracking helpers for `POST /api/sessions/<id>/input`.
import { readObject as object, readOptionalText } from "./wire.ts";

export const MAX_INPUT_TEXT = 8192;
const CONTROL = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/;

export function newKey(
  fill: (bytes: Uint8Array) => Uint8Array = (bytes) => crypto.getRandomValues(bytes),
): string {
  const bytes = fill(new Uint8Array(16));
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function textProblem(text: string): string | null {
  if (text.trim() === "") return "Nothing to send.";
  const bytes = new TextEncoder().encode(text).length;
  if (bytes > MAX_INPUT_TEXT) return `Too long: ${bytes} bytes, at most ${MAX_INPUT_TEXT}.`;
  if (CONTROL.test(text))
    return "It holds a control character; only tab and line ends are typed.";
  return null;
}

export type Writable = { state: "checking" } | { state: "yes" } | { state: "no"; reason: string };

function refusal(status: number | null, body: unknown): string {
  if (status === null) return "Cannot reach the server.";
  if (status === 401)
    return "Read-only here: this page has no token (open it once as /?token=<SPAWN_SERVE_TOKEN>).";
  if (status === 403)
    return "Read-only from this address: only the owner's own page, an open network's page or the token may type.";
  const error = readOptionalText(object(body).error);
  if (status >= 500) return `Input unavailable: ${error ?? `HTTP ${status}`}.`;
  return error ?? `HTTP ${status}`;
}

export function probeVerdict(status: number | null, body: unknown): Writable {
  if (status === 200 && object(body).writable === true) return { state: "yes" };
  if (status === 200 || status === 400 || status === 404 || status === 405)
    return { state: "no", reason: "Read-only: this server takes no input (an older spawn serve)." };
  return { state: "no", reason: refusal(status, body) };
}

export type SendAnswer =
  | { ok: true; command_id: number }
  | { ok: false; error: string; status: number | null };

export function sendAnswer(status: number | null, body: unknown): SendAnswer {
  const id = object(body).command_id;
  return status !== null && status >= 200 && status < 300 && typeof id === "number"
    ? { ok: true, command_id: id }
    : { ok: false, error: refusal(status, body), status };
}

export const keepsKey = (status: number | null): boolean => status !== 409;

export type MoveAnswer =
  | { ok: true; task: number; session_id: string }
  | { ok: false; error: string; status: number | null };

export function moveAnswer(status: number | null, body: unknown): MoveAnswer {
  const a = object(body);
  return status === 202 && typeof a.task === "number" && typeof a.session_id === "string"
    ? { ok: true, task: a.task, session_id: a.session_id }
    : { ok: false, error: refusal(status, body), status };
}

export interface Sent {
  key: string;
  text: string;
  at_ms: number;
  command_id: number | null;
  error: string | null;
  outcome?: Progress;
}

export interface CommandState {
  command_id: number | null;
  state: string | null;
  succeeded: boolean | null;
  error: string | null;
  finished_at_ms: number | null;
  waiting: boolean;
}

export type Progress =
  | { stage: "sending" }
  | { stage: "refused"; error: string }
  | { stage: "queued"; command_id: number }
  | { stage: "waiting"; command_id: number }
  | { stage: "typed"; command_id: number; at_ms: number | null }
  | { stage: "failed"; command_id: number; error: string };

export function progress(sent: Sent, commands: readonly CommandState[] | null): Progress {
  if (sent.error !== null) return { stage: "refused", error: sent.error };
  const id = sent.command_id;
  if (id === null) return { stage: "sending" };
  const cmd = commands?.find((e) => e.command_id === id);
  if (!cmd) return sent.outcome ?? { stage: "queued", command_id: id };
  if (cmd.state === "finished") {
    return cmd.succeeded === true
      ? { stage: "typed", command_id: id, at_ms: cmd.finished_at_ms }
      : { stage: "failed", command_id: id, error: cmd.error ?? "failed" };
  }
  return { stage: cmd.waiting ? "waiting" : "queued", command_id: id };
}

export const settled = (state: Progress): boolean =>
  state.stage === "typed" || state.stage === "failed" || state.stage === "refused";

export function withOutcomes(sent: Sent[], commands: readonly CommandState[] | null): Sent[] {
  let changed = false;
  const next = sent.map((entry) => {
    if (entry.command_id === null || entry.outcome) return entry;
    const state = progress(entry, commands);
    if (state.stage !== "typed" && state.stage !== "failed") return entry;
    changed = true;
    return { ...entry, outcome: state };
  });
  return changed ? next : sent;
}

export function serialPoll<T>(
  read: (signal: AbortSignal) => Promise<T>,
  take: (value: T) => void,
): { tick: () => Promise<void>; stop: () => void } {
  let inFlight = false;
  let stopped = false;
  let controller: AbortController | null = null;
  return {
    tick: async () => {
      if (inFlight || stopped) return;
      inFlight = true;
      controller = new AbortController();
      try {
        const value = await read(controller.signal);
        if (!stopped) take(value);
      } catch {
        /* keep last reading */
      } finally {
        inFlight = false;
      }
    },
    stop: () => {
      stopped = true;
      controller?.abort();
    },
  };
}

export const withSent = (sent: readonly Sent[], entry: Sent, keep = 3): Sent[] =>
  [entry, ...sent.filter((o) => o.key !== entry.key)].slice(0, keep);

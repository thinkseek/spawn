// Home's one action list (issue #338): `GET /api/actions`, the owner's
// "Needs you" folded with the approvals queue, each thing said once, with
// its counts (crates/spawn-cli/src/serve/actions.rs). The server decides
// every item, its tone, its words, its command and the counts; the page
// only reads them, names a session's agent in an alert's title, and hides
// for a moment an approval it has just answered.
//
// Pure (type imports only, `approvals.ts` aside), tested in
// web/test/actions.test.ts.

import type { Approval } from "./approvals";
import { normalizeApprovals } from "./approvals.ts";
import type { Locale } from "./i18n";

/** `act`: the owner has something to do; `know`: worth knowing. */
export type NeedTone = "act" | "know";

/** One item of the list that is not an approval. */
export interface ActionNeed {
  key: string;
  tone: NeedTone;
  /** The alert's kind, for an alert. */
  kind: string | null;
  /** What it is, in a few words; an alert's subject follows it. */
  title: string;
  /** An alert's subject: after ` · ` in its title, as its agent's name
   * when `session` names one. */
  subject: string | null;
  detail: string | null;
  /** The whole text when `detail` shortens it; shown on expand. */
  full: string | null;
  since_ms: number | null;
  /** The command that acts on it, to copy. */
  command: string | null;
  /** A halted mission's resume from the page. */
  resume: { mission: number; halt: number } | null;
  /** The session whose page answers it. */
  session: string | null;
  /** An alert's judgement verb (objective 092). */
  judge: string | null;
  /** The prompts in the queue that answer it: it is shown only while
   * each of them is hidden as answered (none: always). */
  behind: string[];
}

export interface ActionCounts {
  /** The sidebar badge and the card: approvals and needs to act on. */
  act: number;
  know: number;
  /** The Overview's status: needs to act on, and the outages among them. */
  needs_act: number;
  outages: number;
}

export interface Actions {
  generated_at_ms: number | null;
  needs: ActionNeed[];
  approvals: Approval[];
  counts: ActionCounts;
  /** The boards the server could not read for it. */
  unread: Array<{ board: string; error: string }>;
}

type JsonObject = Record<string, unknown>;

const object = (value: unknown): JsonObject | null =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? (value as JsonObject) : null;
const text = (value: unknown): string | null => (typeof value === "string" ? value : null);
const number = (value: unknown): number | null =>
  typeof value === "number" && Number.isFinite(value) ? value : null;
const strings = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((entry): entry is string => typeof entry === "string") : [];

function need(raw: unknown): ActionNeed | null {
  const value = object(raw);
  const key = text(value?.key);
  if (!value || !key || (value.tone !== "act" && value.tone !== "know")) return null;
  const resume = object(value.resume);
  const mission = number(resume?.mission);
  const halt = number(resume?.halt);
  return {
    key,
    tone: value.tone,
    kind: text(value.kind),
    title: text(value.title) ?? "",
    subject: text(value.subject),
    detail: text(value.detail),
    full: text(value.full),
    since_ms: number(value.since_ms),
    command: text(value.command),
    resume: mission !== null && halt !== null ? { mission, halt } : null,
    session: text(value.session),
    judge: text(value.judge),
    behind: strings(value.behind),
  };
}

/** `/api/actions`' answer; one that is not `{needs: [...], approvals:
 * [...]}` throws (the read failed, not "nothing to do"). */
export function normalizeActions(raw: unknown): Actions {
  const value = object(raw);
  if (!value || !Array.isArray(value.needs) || !Array.isArray(value.approvals)) {
    throw new Error("not an action list");
  }
  const counts = object(value.counts);
  return {
    generated_at_ms: number(value.generated_at_ms),
    needs: value.needs.map(need).filter((entry): entry is ActionNeed => entry !== null),
    approvals: normalizeApprovals({ items: value.approvals }).items,
    counts: {
      act: number(counts?.act) ?? 0,
      know: number(counts?.know) ?? 0,
      needs_act: number(counts?.needs_act) ?? 0,
      outages: number(counts?.outages) ?? 0,
    },
    unread: (Array.isArray(value.unread) ? value.unread : []).flatMap((entry) => {
      const fields = object(entry);
      const board = text(fields?.board);
      return board ? [{ board, error: text(fields?.error) ?? "" }] : [];
    }),
  };
}

/** The list's URL in `locale`. */
export function actionsUrl(locale: Locale): string {
  return `/api/actions?locale=${locale}`;
}

export async function fetchActions(locale: Locale, signal: AbortSignal): Promise<Actions> {
  const { readApi } = await import("./api.ts");
  return readApi(actionsUrl(locale), signal, normalizeActions);
}

/** An item's title as the page shows it: an alert's subject after it, a
 * session as its agent's one name. */
export function needTitle(item: ActionNeed, nameOf: (session: string) => string | null): string {
  if (item.subject === null) return item.title;
  const named = item.session !== null ? nameOf(item.session) : null;
  return `${item.title} · ${named ?? item.subject}`;
}

/** What the card shows while the approvals `hidden` (answered a moment
 * ago) are hidden: the other approvals, each need no shown prompt answers,
 * and the server's counts less what is hidden and plus what shows again. */
export function shownActions(
  actions: Actions,
  hidden: ReadonlySet<string>,
): { approvals: Approval[]; needs: ActionNeed[]; act: number; know: number } {
  const approvals = actions.approvals.filter((item) => !hidden.has(item.id));
  const needs = actions.needs.filter((item) => item.behind.every((id) => hidden.has(id)));
  const back = needs.filter((item) => item.behind.length > 0);
  const backAct = back.filter((item) => item.tone === "act").length;
  return {
    approvals,
    needs,
    act: actions.counts.act - (actions.approvals.length - approvals.length) + backAct,
    know: actions.counts.know + back.length - backAct,
  };
}

/* The gate's side of a task in its panel: how close its mission is to a
 * halt, and, on the reader's ask, every gate check with its log
 * (`/api/tasks/<n>/gate`, read only while the section is open). Wave 5
 * Track 5B / #472 moves the read onto the shared ResourceStore hook and
 * #384 adds the Causal Chain explorer with jump-to-gate-log anchors. */

import { ChevronRight, ShieldAlert } from "lucide-react";
import { useCallback, useMemo, useRef, useState } from "react";

import { chainFromTaskDetail } from "../../causalTrace.ts";
import { clockTime, relativeTime } from "../../format";
import { useTaskGateDetail } from "../../taskGateResource.ts";
import { CausalChain } from "../causal/CausalChain";
import { GateLog } from "../rsi/GateLog";
import { VerdictBadge } from "../rsi/Phase";
import { cx, tr, useLocale } from "../ui";

/** An objective mission's halt guards (`/api/objectives`): gate rejections
 * and aborts in a row, and the count at which the mission halts. */
export interface HaltGuards {
  rejections: number;
  aborts: number;
  limit: number;
}

/** The guards that have started counting, as chips; nothing while both are
 * at zero (a clean run says nothing). */
export function HaltGuardChips({ guards }: { guards: HaltGuards | null }) {
  const { locale } = useLocale();
  if (!guards || (guards.rejections === 0 && guards.aborts === 0)) return null;
  const chip = (value: number, zh: string, en: string) => {
    if (value === 0) return null;
    const tripped = value >= guards.limit;
    return (
      <span
        className={cx(
          "tnum inline-flex h-5 items-center gap-1 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
          tripped ? "bg-fail-tint text-destructive ring-destructive/25" : "bg-wait-tint text-warning ring-warning/25",
        )}
        title={tr(
          locale,
          `连续 ${guards.limit} 次即暂停任务`,
          `The mission halts at ${guards.limit} in a row`,
        )}
      >
        <ShieldAlert size={11} aria-hidden="true" />
        {tr(locale, `${zh} ${value}/${guards.limit}`, `${en} ${value}/${guards.limit}`)}
      </span>
    );
  };
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {chip(guards.rejections, "连续拒绝", "Rejected in a row")}
      {chip(guards.aborts, "连续中止", "Aborted in a row")}
    </div>
  );
}

/** Every gate check of the task, newest first, read when opened. */
export function TaskGateChecks({ task, settled }: { task: number; settled: boolean }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  return (
    <details className="group min-w-0" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="flex cursor-pointer list-none items-center gap-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground select-none hover:text-muted-foreground [&::-webkit-details-marker]:hidden">
        <ChevronRight size={12} className="transition-transform group-open:rotate-90" />
        {tr(locale, "门禁检查", "Gate checks")}
      </summary>
      {open && <GateChecks task={task} settled={settled} />}
    </details>
  );
}

/** The gate list + causal chain for one task, mounted only while the
 * `<details>` is open (and directly by the render smoke test). */
export function GateChecks({ task, settled }: { task: number; settled: boolean }) {
  const { locale } = useLocale();
  const detail = useTaskGateDetail(task, settled);
  const listRef = useRef<HTMLOListElement | null>(null);
  const chain = useMemo(() => (detail.data ? chainFromTaskDetail(detail.data) : null), [detail.data]);

  /** Jump from a Causal Chain node to the matching gate record: open its
   * `<details>` and scroll the row into view. The gate rows carry
   * `data-gate-at` equal to the verdict's `at_ms` the chain anchors on. */
  const jumpToGate = useCallback((gateAtMs: number | null) => {
    const list = listRef.current;
    if (!list || gateAtMs == null) return;
    const row = list.querySelector<HTMLLIElement>(`[data-gate-at="${gateAtMs}"]`);
    if (!row) return;
    const details = row.querySelector("details");
    if (details) details.open = true;
    row.scrollIntoView({ block: "center", behavior: "smooth" });
  }, []);

  const gates = detail.data ? [...detail.data.gates].reverse() : null;
  if (!gates) {
    return (
      <p className="mt-1.5 text-caption text-faint-foreground">
        {detail.error
          ? tr(locale, `无法读取门禁记录：${detail.error}`, `Could not read the gate records: ${detail.error}`)
          : tr(locale, "读取中…", "Reading…")}
      </p>
    );
  }
  if (gates.length === 0) {
    return (
      <div className="mt-1.5 space-y-2">
        {chain ? <CausalChain chain={chain} onJumpGate={jumpToGate} /> : null}
        <p className="text-caption text-faint-foreground">{tr(locale, "尚未经过门禁。", "Not gated yet.")}</p>
      </div>
    );
  }
  return (
    <div className="mt-1.5 space-y-2">
      {chain ? <CausalChain chain={chain} onJumpGate={jumpToGate} /> : null}
      <ol ref={listRef} className="space-y-2">
        {gates.map((gate, index) => (
          <li
            key={`${gate.at_ms}-${index}`}
            data-gate-at={gate.at_ms}
            className="rounded-md border border-surface-border"
          >
            <details open={index === 0} className="group/gate">
              <summary className="flex cursor-pointer list-none items-center gap-2 px-2.5 py-1.5 [&::-webkit-details-marker]:hidden">
                <VerdictBadge verdict={gate.verdict} />
                <span className="min-w-0 flex-1 truncate text-caption text-foreground/85" title={gate.reason ?? undefined}>
                  {gate.reason ?? ""}
                </span>
                <span className="tnum shrink-0 text-micro text-faint-foreground" title={clockTime(gate.at_ms)}>
                  {relativeTime(gate.at_ms, locale)}
                </span>
              </summary>
              {gate.log?.trim() ? (
                <div className="max-h-72 overflow-auto border-t border-surface-border">
                  <GateLog log={gate.log} />
                </div>
              ) : null}
            </details>
          </li>
        ))}
      </ol>
    </div>
  );
}

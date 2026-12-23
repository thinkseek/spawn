import { ChevronRight, ShieldAlert } from "lucide-react";
import { useCallback, useMemo, useRef, useState } from "react";

import { chainFromTaskDetail } from "../../causalTrace.ts";
import { clockTime, relativeTime } from "../../format";
import { formatPercent, percentChange } from "../../rsi";
import { useTaskGateDetail } from "../../taskGateResource.ts";
import { readObjectOrNull } from "../../wire";
import { CausalChain } from "../causal/CausalChain";
import { VerdictBadge, formatNumber } from "../rsi/Phase";
import { cx, tr, useLocale } from "../ui";

export interface HaltGuards {
  rejections: number;
  aborts: number;
  limit: number;
}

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
        title={tr(locale, `连续 ${guards.limit} 次即暂停任务`, `The mission halts at ${guards.limit} in a row`)}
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

export function TaskGateChecks({ task, settled }: { task: number; settled: boolean }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  return (
    <details className="group min-w-0" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary
        className={cx(
          "flex cursor-pointer list-none items-center gap-1 text-micro font-medium uppercase",
          "tracking-[0.08em] text-faint-foreground select-none hover:text-muted-foreground",
          "[&::-webkit-details-marker]:hidden",
        )}
      >
        <ChevronRight size={12} className="transition-transform group-open:rotate-90" />
        {tr(locale, "门禁检查", "Gate checks")}
      </summary>
      {open && <GateChecks task={task} settled={settled} />}
    </details>
  );
}

export function GateChecks({ task, settled }: { task: number; settled: boolean }) {
  const { locale } = useLocale();
  const detail = useTaskGateDetail(task, settled);
  const listRef = useRef<HTMLOListElement | null>(null);
  const chain = useMemo(() => (detail.data ? chainFromTaskDetail(detail.data) : null), [detail.data]);

  const jumpToGate = useCallback((gateAtMs: number | null) => {
    const row = gateAtMs == null ? null : listRef.current?.querySelector<HTMLLIElement>(`[data-gate-at="${gateAtMs}"]`);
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
  return (
    <div className="mt-1.5 space-y-2">
      {chain && <CausalChain chain={chain} onJumpGate={jumpToGate} />}
      {gates.length === 0 ? (
        <p className="text-caption text-faint-foreground">{tr(locale, "尚未经过门禁。", "Not gated yet.")}</p>
      ) : (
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
                {gate.log?.trim() && (
                  <div className="max-h-72 overflow-auto border-t border-surface-border">
                    <GateLog log={gate.log} />
                  </div>
                )}
              </details>
            </li>
          ))}
        </ol>
      )}
    </div>
  );
}

function verdictOf(line: string): { accepted: boolean; reason: string | null } | null {
  const trimmed = line.trim();
  if (!trimmed.startsWith("{")) return null;
  try {
    const raw = readObjectOrNull(JSON.parse(trimmed));
    if (!raw || typeof raw.verdict !== "string") return null;
    return { accepted: raw.verdict === "accepted", reason: typeof raw.reason === "string" ? raw.reason : null };
  } catch {
    return null;
  }
}

function metricOf(text: string) {
  const match = /^METRIC (\S+)\s*(.*)$/.exec(text);
  if (!match) return null;
  const fields: Record<string, number> = {};
  for (const pair of match[2].matchAll(/(\w+)=(-?[\d.]+)/g)) fields[pair[1]] = Number(pair[2]);
  return { name: match[1], baseline: fields.baseline ?? null, candidate: fields.candidate ?? null };
}

function GateLog({ log }: { log: string }) {
  const { t } = useLocale();
  return (
    <div className="py-2 font-mono text-[12px] leading-5">
      {log.replace(/\n+$/, "").split("\n").map((line, index) => {
        const scenario = line.startsWith("| ") || line === "|";
        const text = scenario ? line.slice(2) : line;
        const verdict = !scenario ? verdictOf(line) : null;
        if (verdict) {
          return (
            <div
              key={index}
              className={cx(
                "mx-4 my-2 flex items-center gap-3 rounded-md px-3 py-2 ring-1 ring-inset",
                verdict.accepted
                  ? "bg-ok-tint text-success ring-success/25"
                  : "bg-destructive/10 text-destructive ring-destructive/25",
              )}
            >
              <span className="font-sans text-label font-semibold">
                {verdict.accepted ? t("结论：通过", "Verdict: accepted") : t("结论：拒绝", "Verdict: rejected")}
              </span>
              {verdict.reason && <span className="min-w-0 break-words text-foreground/80">{verdict.reason}</span>}
            </div>
          );
        }
        const metric = metricOf(text);
        const body = metric ? (
          <span className="flex flex-wrap items-baseline gap-x-3 rounded bg-info-tint px-2 py-0.5 ring-1 ring-info/20 ring-inset">
            <span className="font-semibold text-info">METRIC</span>
            <span className="text-foreground">{metric.name}</span>
            <span className="tnum text-muted-foreground">
              baseline <span className="text-foreground">{formatNumber(metric.baseline)}</span>
            </span>
            <span className="tnum text-muted-foreground">
              candidate <span className="text-foreground">{formatNumber(metric.candidate)}</span>
            </span>
            <span className="tnum text-muted-foreground">
              {formatPercent(percentChange(metric.baseline, metric.candidate))}
            </span>
          </span>
        ) : /^==\s/.test(text) ? (
          <span className="font-semibold text-foreground">{text.replace(/^==\s*/, "")}</span>
        ) : /\b(FAIL|FAILED|error|panicked)\b/.test(text) ? (
          <span className="text-destructive">{text || " "}</span>
        ) : (
          <span className={scenario ? "text-foreground/85" : "text-muted-foreground"}>{text || " "}</span>
        );
        return (
          <div key={index} className="flex px-4">
            <span aria-hidden="true" className={cx("w-4 shrink-0 select-none", scenario ? "text-faint-foreground/60" : "text-transparent")}>
              │
            </span>
            <span className="min-w-0 flex-1 whitespace-pre-wrap break-words">{body}</span>
          </div>
        );
      })}
    </div>
  );
}

// Interactive Causal Trace Explorer (Wave 5 Track 5B / issue #384 Part A):
// the linear four-stage Chain Strip (commit -> checkpoint -> report
// revision -> failing scenario) and the Inspector with copyable identifiers,
// a bounded expandable log excerpt and jump links to the gate log panel or
// the session trace route. All labels are bilingual; status/node tones use
// the app's semantic theme tokens (WCAG-checked by `scripts/contrast.mjs`).

import { Check, ChevronDown, Copy, ExternalLink, ScrollText } from "lucide-react";
import { Fragment, useState } from "react";

import {
  CAUSAL_STAGE_ORDER,
  CAUSAL_STAGE_WORDS,
  CAUSAL_STATUS_TONE,
  CAUSAL_STATUS_WORDS,
  type CausalChain as CausalChainModel,
  type CausalNode,
  type CausalStage,
  type CausalStatus,
  type CausalTone,
} from "../../causalTrace.ts";
import { relativeTime } from "../../format.ts";
import { hashFor } from "../../navigation.ts";
import { cx, tr, useLocale } from "../ui";

const TONE_BADGE: Record<CausalTone, string> = {
  ok: "bg-ok-tint text-success ring-success/25",
  warn: "bg-wait-tint text-warning ring-warning/25",
  bad: "bg-fail-tint text-destructive ring-destructive/25",
  info: "bg-info-tint text-info ring-info/25",
  muted: "bg-muted text-muted-foreground ring-surface-border",
};

const TONE_DOT: Record<CausalTone, string> = {
  ok: "bg-success",
  warn: "bg-warning",
  bad: "bg-destructive",
  info: "bg-info",
  muted: "bg-muted-foreground/60",
};

const TONE_TEXT: Record<CausalTone, string> = {
  ok: "text-success",
  warn: "text-warning",
  bad: "text-destructive",
  info: "text-info",
  muted: "text-muted-foreground",
};

/** The four-state disposition badge with the raw token in `data-*` for
 * tests and styling hooks. */
export function CausalStatusBadge({
  status,
  className,
}: {
  status: CausalStatus;
  className?: string;
}) {
  const { locale } = useLocale();
  const words = CAUSAL_STATUS_WORDS[status];
  return (
    <span
      data-causal-status={status}
      title={status}
      className={cx(
        "inline-flex h-5 shrink-0 items-center gap-1 rounded-md px-1.5 text-micro font-semibold ring-1 ring-inset",
        TONE_BADGE[CAUSAL_STATUS_TONE[status]],
        className,
      )}
    >
      <span className={cx("h-1.5 w-1.5 rounded-full", TONE_DOT[CAUSAL_STATUS_TONE[status]])} aria-hidden="true" />
      {tr(locale, words.zh, words.en)}
    </span>
  );
}

/** Small one-click copy button for an identifier/value. */
function CopyValueButton({ value, label }: { value: string; label: string }) {
  const { locale } = useLocale();
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      aria-label={label}
      title={tr(locale, "复制", "Copy")}
      onClick={() => {
        void navigator.clipboard?.writeText(value).then(
          () => {
            setCopied(true);
            window.setTimeout(() => setCopied(false), 1_500);
          },
          () => setCopied(false),
        );
      }}
      className="inline-flex h-6 shrink-0 items-center gap-1 rounded-chip px-1.5 text-micro font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    >
      {copied ? <Check size={11} className="text-success" aria-hidden="true" /> : <Copy size={11} aria-hidden="true" />}
      {copied ? tr(locale, "已复制", "Copied") : null}
    </button>
  );
}

/** The linear clickable four-stage rail. */
export function CausalChainStrip({
  chain,
  selected,
  onSelect,
}: {
  chain: CausalChainModel;
  selected: CausalStage;
  onSelect: (stage: CausalStage) => void;
}) {
  const { locale } = useLocale();
  return (
    <ol className="flex items-stretch gap-1 overflow-x-auto pb-1" aria-label={tr(locale, "因果链步骤", "Causal chain steps")}>
      {chain.nodes.map((node, index) => {
        const words = CAUSAL_STAGE_WORDS[node.stage];
        const active = node.stage === selected;
        return (
          <Fragment key={node.id}>
            <li className="min-w-[7.5rem] flex-1">
              <button
                type="button"
                aria-pressed={active}
                data-causal-stage={node.stage}
                onClick={() => onSelect(node.stage)}
                className={cx(
                  "flex h-full w-full min-w-0 flex-col items-start gap-0.5 rounded-md border px-2 py-1.5 text-left transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                  active
                    ? "border-ring/60 bg-surface-hover ring-1 ring-ring/40"
                    : "border-surface-border bg-surface/40 hover:border-foreground/20 hover:bg-surface-hover",
                )}
              >
                <span className="flex w-full items-center gap-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                  <span className={cx("h-1.5 w-1.5 shrink-0 rounded-full", TONE_DOT[node.tone])} aria-hidden="true" />
                  <span className="truncate">{tr(locale, words.zh, words.en)}</span>
                </span>
                <span
                  className={cx("w-full truncate font-mono text-caption font-semibold", TONE_TEXT[node.tone])}
                  title={node.title}
                >
                  {node.title}
                </span>
              </button>
            </li>
            {index < chain.nodes.length - 1 ? (
              <li aria-hidden="true" className="flex shrink-0 items-center text-faint-foreground">
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                  <path d="M5 12h14" />
                  <path d="m12 5 7 7-7 7" />
                </svg>
              </li>
            ) : null}
          </Fragment>
        );
      })}
    </ol>
  );
}

/** The inspector for one selected stage: identifier, context, bounded
 * excerpt with expand/collapse and jump links. State resets per stage via
 * the `key` the parent puts on this component. */
export function CausalInspector({
  chain,
  stage,
  onJumpGate,
}: {
  chain: CausalChainModel;
  stage: CausalStage;
  onJumpGate?: (gateAtMs: number | null) => void;
}) {
  const { locale } = useLocale();
  const [expanded, setExpanded] = useState(false);
  const node: CausalNode | undefined = chain.nodes.find((candidate) => candidate.stage === stage);
  if (!node) return null;
  const stageWords = CAUSAL_STAGE_WORDS[node.stage];
  const copyValue = node.detail ?? node.title;

  return (
    <div className="mt-2 rounded-md border border-surface-border bg-inset/25 p-2">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <span className="text-micro font-semibold uppercase tracking-[0.08em] text-faint-foreground">
          {tr(locale, stageWords.zh, stageWords.en)}
        </span>
        <span className={cx("min-w-0 break-all font-mono text-caption font-semibold", TONE_TEXT[node.tone])}>
          {node.title}
        </span>
        {node.detail ? <CopyValueButton value={copyValue} label={tr(locale, "复制该值", "Copy this value")} /> : null}
        {node.atMs != null ? (
          <span className="tnum ml-auto shrink-0 text-micro text-faint-foreground" title={new Date(node.atMs).toISOString()}>
            {relativeTime(node.atMs, locale)}
          </span>
        ) : null}
      </div>
      {node.meta ? (
        <p className="mt-1 break-words text-caption text-foreground/80" title={node.meta}>
          {node.meta}
        </p>
      ) : null}

      {node.excerpt ? (
        <div className="mt-1.5">
          <pre
            data-causal-excerpt={node.stage}
            className={cx(
              "overflow-auto whitespace-pre-wrap break-words rounded-chip border border-surface-border/70 bg-surface/70 p-2 font-mono text-micro leading-relaxed text-foreground/85",
              expanded ? "max-h-72" : "max-h-36",
            )}
          >
            {expanded ? node.excerptExpanded ?? node.excerpt : node.excerpt}
          </pre>
          {node.excerptTruncated ? (
            <button
              type="button"
              aria-expanded={expanded}
              onClick={() => setExpanded((current) => !current)}
              className="mt-1 inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium text-info transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <ChevronDown size={12} aria-hidden="true" className={cx("transition-transform", expanded && "rotate-180")} />
              {expanded ? tr(locale, "收起摘录", "Collapse excerpt") : tr(locale, "展开完整摘录", "Expand excerpt")}
            </button>
          ) : null}
        </div>
      ) : null}

      {node.jump ? (
        <div className="mt-1.5 flex flex-wrap items-center gap-2">
          {node.jump.target === "gate_log" && onJumpGate ? (
            <button
              type="button"
              data-causal-jump="gate-log"
              onClick={() => onJumpGate(node.jump?.gateAtMs ?? null)}
              className="inline-flex h-7 items-center gap-1.5 rounded-chip border border-surface-border px-2 text-micro font-medium text-foreground/85 transition-colors hover:border-ring/50 hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <ScrollText size={12} aria-hidden="true" />
              {tr(locale, "定位门禁日志", "Locate gate log")}
            </button>
          ) : null}
          {node.jump.target === "session_trace" && node.jump.sessionId ? (
            <a
              data-causal-jump="session-trace"
              href={hashFor({ view: "sessions", detail: node.jump.sessionId })}
              className="inline-flex h-7 items-center gap-1.5 rounded-chip border border-surface-border px-2 text-micro font-medium text-foreground/85 transition-colors hover:border-ring/50 hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <ExternalLink size={12} aria-hidden="true" />
              {tr(locale, "打开会话 Trace", "Open session trace")}
            </a>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/** The full explorer: status badge + strip + inspector. The selected stage
 * defaults to the failing scenario (the reason the chain is shown). */
export function CausalChain({
  chain,
  onJumpGate,
  className,
  defaultStage = "failing_scenario",
}: {
  chain: CausalChainModel;
  onJumpGate?: (gateAtMs: number | null) => void;
  className?: string;
  defaultStage?: CausalStage;
}) {
  const { locale } = useLocale();
  const [selected, setSelected] = useState<CausalStage>(defaultStage);
  return (
    <section
      data-causal-chain={chain.id}
      className={cx("rounded-lg border border-surface-border bg-surface/60 p-2.5", className)}
      aria-label={tr(locale, "因果链", "Causal chain")}
    >
      <header className="mb-2 flex flex-wrap items-center gap-2">
        <CausalStatusBadge status={chain.status} />
        <span className="text-micro text-faint-foreground">
          {chain.source === "task"
            ? tr(locale, "任务因果链", "Task causal chain")
            : tr(locale, "告警因果链", "Alert causal chain")}
        </span>
      </header>
      <CausalChainStrip chain={chain} selected={selected} onSelect={setSelected} />
      <CausalInspector key={selected} chain={chain} stage={selected} onJumpGate={onJumpGate} />
    </section>
  );
}

export { CAUSAL_STAGE_ORDER };

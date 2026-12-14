import { ArrowRight, ChevronDown, ExternalLink, ScrollText } from "lucide-react";
import { Fragment, useState } from "react";

import {
  CAUSAL_STAGE_ORDER,
  CAUSAL_STAGE_WORDS,
  CAUSAL_STATUS_TONE,
  CAUSAL_STATUS_WORDS,
  type CausalChain as CausalChainModel,
  type CausalStage,
  type CausalStatus,
  type CausalTone,
} from "../../causalTrace.ts";
import { relativeTime } from "../../format.ts";
import { hashFor } from "../../navigation.ts";
import { CAPS_LABEL, CopyTextButton, FOCUS_RING, cx, useLocale } from "../ui";

const TONE_STYLE: Record<CausalTone, { badge: string; dot: string; text: string }> = {
  ok: { badge: "bg-ok-tint text-success ring-success/25", dot: "bg-success", text: "text-success" },
  warn: { badge: "bg-wait-tint text-warning ring-warning/25", dot: "bg-warning", text: "text-warning" },
  bad: {
    badge: "bg-fail-tint text-destructive ring-destructive/25",
    dot: "bg-destructive",
    text: "text-destructive",
  },
  info: { badge: "bg-info-tint text-info ring-info/25", dot: "bg-info", text: "text-info" },
  muted: {
    badge: "bg-muted text-muted-foreground ring-surface-border",
    dot: "bg-muted-foreground/60",
    text: "text-muted-foreground",
  },
};

const JUMP_CLS = cx(
  "inline-flex h-7 items-center gap-1.5 rounded-chip border border-surface-border px-2",
  "text-micro font-medium text-foreground/85 transition-colors hover:border-ring/50 hover:bg-surface-hover",
  FOCUS_RING,
);

export function CausalStatusBadge(p: { status: CausalStatus; className?: string }) {
  const { t } = useLocale();
  const words = CAUSAL_STATUS_WORDS[p.status];
  const style = TONE_STYLE[CAUSAL_STATUS_TONE[p.status]];
  return (
    <span
      data-causal-status={p.status}
      title={p.status}
      className={cx(
        "inline-flex h-5 shrink-0 items-center gap-1 rounded-md px-1.5 text-micro font-semibold ring-1 ring-inset",
        style.badge,
        p.className,
      )}
    >
      <span className={cx("h-1.5 w-1.5 rounded-full", style.dot)} aria-hidden="true" />
      {t(words.zh, words.en)}
    </span>
  );
}

export function CausalChainStrip(p: {
  chain: CausalChainModel;
  selected: CausalStage;
  onSelect: (stage: CausalStage) => void;
}) {
  const { t } = useLocale();
  return (
    <ol className="flex items-stretch gap-1 overflow-x-auto pb-1" aria-label={t("因果链步骤", "Causal chain steps")}>
      {p.chain.nodes.map((node, i) => {
        const words = CAUSAL_STAGE_WORDS[node.stage];
        const style = TONE_STYLE[node.tone];
        const active = node.stage === p.selected;
        return (
          <Fragment key={node.id}>
            <li className="min-w-[7.5rem] flex-1">
              <button
                type="button"
                aria-pressed={active}
                data-causal-stage={node.stage}
                onClick={() => p.onSelect(node.stage)}
                className={cx(
                  "flex h-full w-full min-w-0 flex-col items-start gap-0.5 rounded-md border",
                  "px-2 py-1.5 text-left transition-colors",
                  FOCUS_RING,
                  active
                    ? "border-ring/60 bg-surface-hover ring-1 ring-ring/40"
                    : "border-surface-border bg-surface/40 hover:border-foreground/20 hover:bg-surface-hover",
                )}
              >
                <span className={cx("flex w-full items-center gap-1", CAPS_LABEL)}>
                  <span className={cx("h-1.5 w-1.5 shrink-0 rounded-full", style.dot)} aria-hidden="true" />
                  <span className="truncate">{t(words.zh, words.en)}</span>
                </span>
                <span
                  className={cx("w-full truncate font-mono text-caption font-semibold", style.text)}
                  title={node.title}
                >
                  {node.title}
                </span>
              </button>
            </li>
            {i < p.chain.nodes.length - 1 && (
              <li aria-hidden="true" className="flex shrink-0 items-center text-faint-foreground">
                <ArrowRight size={12} />
              </li>
            )}
          </Fragment>
        );
      })}
    </ol>
  );
}

export function CausalInspector(p: {
  chain: CausalChainModel;
  stage: CausalStage;
  onJumpGate?: (gateAtMs: number | null) => void;
}) {
  const { locale, t } = useLocale();
  const [expanded, setExpanded] = useState(false);
  const node = p.chain.nodes.find((c) => c.stage === p.stage);
  if (!node) return null;
  const stageWords = CAUSAL_STAGE_WORDS[node.stage];

  return (
    <div className="mt-2 rounded-md border border-surface-border bg-inset/25 p-2">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <span className={cx(CAPS_LABEL, "font-semibold")}>{t(stageWords.zh, stageWords.en)}</span>
        <span className={cx("min-w-0 break-all font-mono text-caption font-semibold", TONE_STYLE[node.tone].text)}>
          {node.title}
        </span>
        {node.detail && <CopyTextButton locale={locale} text={node.detail} label={t("复制", "Copy")} />}
        {node.atMs != null && (
          <span
            className="tnum ml-auto shrink-0 text-micro text-faint-foreground"
            title={new Date(node.atMs).toISOString()}
          >
            {relativeTime(node.atMs, locale)}
          </span>
        )}
      </div>
      {node.meta && (
        <p className="mt-1 break-words text-caption text-foreground/80" title={node.meta}>
          {node.meta}
        </p>
      )}
      {node.excerpt && (
        <div className="mt-1.5">
          <pre
            data-causal-excerpt={node.stage}
            className={cx(
              "overflow-auto whitespace-pre-wrap break-words rounded-chip border border-surface-border/70",
              "bg-surface/70 p-2 font-mono text-micro leading-relaxed text-foreground/85",
              expanded ? "max-h-72" : "max-h-36",
            )}
          >
            {expanded ? (node.excerptExpanded ?? node.excerpt) : node.excerpt}
          </pre>
          {node.excerptTruncated && (
            <button
              type="button"
              aria-expanded={expanded}
              onClick={() => setExpanded((v) => !v)}
              className={cx(
                "mt-1 inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium",
                "text-info transition-colors hover:bg-surface-hover",
                FOCUS_RING,
              )}
            >
              <ChevronDown
                size={12}
                aria-hidden="true"
                className={cx("transition-transform", expanded && "rotate-180")}
              />
              {expanded ? t("收起摘录", "Collapse excerpt") : t("展开完整摘录", "Expand excerpt")}
            </button>
          )}
        </div>
      )}
      {node.jump && (
        <div className="mt-1.5 flex flex-wrap items-center gap-2">
          {node.jump.target === "gate_log" && p.onJumpGate && (
            <button
              type="button"
              data-causal-jump="gate-log"
              onClick={() => p.onJumpGate!(node.jump?.gateAtMs ?? null)}
              className={JUMP_CLS}
            >
              <ScrollText size={12} aria-hidden="true" />
              {t("定位门禁日志", "Locate gate log")}
            </button>
          )}
          {node.jump.target === "session_trace" && node.jump.sessionId && (
            <a
              data-causal-jump="session-trace"
              href={hashFor({ view: "sessions", detail: node.jump.sessionId })}
              className={JUMP_CLS}
            >
              <ExternalLink size={12} aria-hidden="true" />
              {t("打开会话 Trace", "Open session trace")}
            </a>
          )}
        </div>
      )}
    </div>
  );
}

export function CausalChain(p: {
  chain: CausalChainModel;
  onJumpGate?: (gateAtMs: number | null) => void;
  className?: string;
  defaultStage?: CausalStage;
}) {
  const { t } = useLocale();
  const [selected, setSelected] = useState<CausalStage>(p.defaultStage ?? "failing_scenario");
  return (
    <section
      data-causal-chain={p.chain.id}
      className={cx("rounded-lg border border-surface-border bg-surface/60 p-2.5", p.className)}
      aria-label={t("因果链", "Causal chain")}
    >
      <header className="mb-2 flex flex-wrap items-center gap-2">
        <CausalStatusBadge status={p.chain.status} />
        <span className="text-micro text-faint-foreground">
          {p.chain.source === "task" ? t("任务因果链", "Task causal chain") : t("告警因果链", "Alert causal chain")}
        </span>
      </header>
      <CausalChainStrip chain={p.chain} selected={selected} onSelect={setSelected} />
      <CausalInspector key={selected} chain={p.chain} stage={selected} onJumpGate={p.onJumpGate} />
    </section>
  );
}

export { CAUSAL_STAGE_ORDER };

import { ChevronDown, ChevronUp, Crosshair } from "lucide-react";
import { memo, useMemo, useState } from "react";

import type { Feature, IntentClause, IntentFilter } from "../../features";
import { intentClauseSummary } from "../../features";
import { FOCUS_RING, cx, useLocale } from "../ui";

export interface RootIntentBarProps {
  inDrawer?: boolean;
  intent: IntentClause[];
  features: Feature[];
  selected: IntentFilter;
  onSelect: (next: IntentFilter) => void;
  /** Open the first capability a clause derives from, so a selection is
   * visible in every view, not only in the state columns. */
  onFocusCapability: (featureId: string) => void;
}

const EMPTY_SUMMARY = { total: 0, verified: 0, live: 0 };

/** The mission's closed root intent (Rule ①) above the map. */
export const RootIntentBar = memo(function RootIntentBar({
  inDrawer = false,
  intent,
  features,
  selected,
  onSelect,
  onFocusCapability,
}: RootIntentBarProps) {
  const { t } = useLocale();
  const [expanded, setExpanded] = useState(false);

  // Single O(F) pass indexing derived features by clause_id (replaces O(C×F) double scans per render).
  const clauseIndex = useMemo(() => {
    const byClause = new Map<string, Feature[]>();
    for (const f of features) {
      for (const cid of f.derives_from) {
        let list = byClause.get(cid);
        if (!list) {
          list = [];
          byClause.set(cid, list);
        }
        if (list[list.length - 1] !== f) list.push(f);
      }
    }
    const out = new Map<string, { summary: ReturnType<typeof intentClauseSummary>; firstId: string | null }>();
    for (const clause of intent) {
      const bucket = byClause.get(clause.id);
      out.set(clause.id, {
        summary: bucket ? intentClauseSummary(bucket, clause.id) : EMPTY_SUMMARY,
        firstId: bucket?.[0]?.id ?? null,
      });
    }
    return out;
  }, [intent, features]);

  if (intent.length === 0) return null;
  const row = expanded || inDrawer;
  const selectedClause = selected.kind === "clause" ? selected.clause_id : null;
  const linkButton = cx(
    "inline-flex shrink-0 items-center gap-0.5 rounded-chip px-1.5 py-px text-micro font-medium hover:underline",
    FOCUS_RING,
  );
  return (
    <section
      data-root-intent="true"
      aria-label={t("根意图", "Root intent")}
      className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 rounded-card border border-surface-border bg-surface px-3 py-2 shadow-card"
    >
      <span
        className="inline-flex shrink-0 items-center gap-1 text-micro font-semibold uppercase tracking-wide text-faint-foreground"
        title={t("每条能力都回溯到它所服务的封闭意图", "Every capability traces back to the closed clause it serves")}
      >
        <Crosshair size={12} aria-hidden="true" />
        {t(`根意图 · ${intent.length}`, `Root intent · ${intent.length}`)}
      </span>
      <span className={cx("order-last flex shrink-0 items-center gap-1", row && "ml-auto")}>
        {selectedClause !== null && (
          <button type="button" onClick={() => onSelect({ kind: "all" })} className={cx(linkButton, "text-info")}>
            {t("显示全部能力", "Show all capabilities")}
          </button>
        )}
        <button
          type="button"
          aria-expanded={expanded}
          onClick={() => setExpanded((prev) => !prev)}
          className={cx(linkButton, "text-muted-foreground hover:text-foreground")}
        >
          {expanded ? <ChevronUp size={12} aria-hidden="true" /> : <ChevronDown size={12} aria-hidden="true" />}
          {expanded ? t("收起", "Collapse") : inDrawer ? t("查看示例", "Examples") : t("展开全部", "Expand all")}
        </button>
      </span>
      <ul className={row ? "order-last flex basis-full flex-col gap-1" : "flex min-w-0 flex-1 flex-wrap gap-1.5"}>
        {intent.map((clause) => {
          const entry = clauseIndex.get(clause.id);
          const summary = entry?.summary ?? EMPTY_SUMMARY;
          const on = selectedClause === clause.id;
          const counts = t(
            `${summary.total} 能力 · ${summary.verified} 已验证 · ${summary.live} 已上线`,
            `${summary.total} ${summary.total === 1 ? "capability" : "capabilities"} · ${summary.verified} verified · ${summary.live} live`,
          );
          const examples = [
            clause.examples.length > 0 ? `${t("示例", "Examples")}: ${clause.examples.join("; ")}` : "",
            clause.counterexamples.length > 0 ? `${t("反例", "Counterexamples")}: ${clause.counterexamples.join("; ")}` : "",
          ].filter(Boolean);
          const proven = summary.verified + summary.live;
          return (
            <li key={clause.id} className={row ? "min-w-0" : "min-w-0 max-w-full"}>
              <button
                type="button"
                aria-pressed={on}
                data-root-intent-clause={clause.id}
                title={[clause.statement, counts, ...examples, clause.id].join("\n")}
                onClick={() => {
                  onSelect(on ? { kind: "all" } : { kind: "clause", clause_id: clause.id });
                  if (!on && entry?.firstId) onFocusCapability(entry.firstId);
                }}
                className={cx(
                  "flex min-w-0 text-left transition-colors",
                  row
                    ? "w-full flex-col gap-0.5 rounded-control px-2 py-1.5"
                    : "h-7 max-w-full items-center gap-2 rounded-full px-3 shadow-hairline",
                  on ? "bg-surface-selected" : "hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <span
                  className={cx(
                    "min-w-0 text-caption",
                    row ? "text-foreground [overflow-wrap:anywhere]" : "max-w-[18rem] truncate",
                    !row && (on ? "font-medium text-foreground" : "text-muted-foreground"),
                  )}
                >
                  {clause.statement}
                </span>
                {row ? (
                  <span className="tnum text-micro text-faint-foreground">
                    {expanded ? [counts, ...examples].join(" · ") : counts}
                  </span>
                ) : (
                  <span
                    className={cx(
                      "tnum shrink-0 text-micro font-medium",
                      summary.live > 0 ? "text-success" : proven > 0 ? "text-info" : "text-faint-foreground",
                    )}
                  >
                    {`${proven}/${summary.total}`}
                  </span>
                )}
              </button>
            </li>
          );
        })}
      </ul>
    </section>
  );
});

import { Crosshair } from "lucide-react";

import type { Feature, IntentClause, IntentFilter } from "../../features";
import { featuresForIntent, intentClauseSummary } from "../../features";
import { FOCUS_RING, cx, tr, useLocale } from "../ui";

export interface RootIntentBarProps {
  intent: IntentClause[];
  features: Feature[];
  selected: IntentFilter;
  onSelect: (next: IntentFilter) => void;
  /** Open the first capability a clause derives from, so a selection is
   * visible in every view, not only in the state columns. */
  onFocusCapability: (featureId: string) => void;
}

/** The mission's closed root intent (Rule ①) above the map: each clause's
 * statement, how many capabilities it derives, and how far their
 * single-truth verdicts got. A clause is a filter: selecting it keeps the
 * capabilities that derive from it and opens the first one. */
export function RootIntentBar({
  intent,
  features,
  selected,
  onSelect,
  onFocusCapability,
}: RootIntentBarProps) {
  const { locale } = useLocale();
  if (intent.length === 0) return null;
  const selectedClause = selected.kind === "clause" ? selected.clause_id : null;
  return (
    <section
      data-root-intent="true"
      aria-label={tr(locale, "根意图", "Root intent")}
      className="flex shrink-0 flex-col gap-1.5 rounded-card border border-surface-border bg-surface px-3 py-2 shadow-card"
    >
      <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-1">
        <span className="inline-flex items-center gap-1 text-micro font-semibold uppercase tracking-wide text-faint-foreground">
          <Crosshair size={12} aria-hidden="true" />
          {tr(locale, "根意图", "Root intent")}
        </span>
        <span className="min-w-0 text-caption text-muted-foreground">
          {tr(
            locale,
            `${intent.length} 条封闭意图：每条能力都回溯到它所服务的意图`,
            `${intent.length} closed clauses: every capability traces back to the intent it serves`,
          )}
        </span>
        {selectedClause !== null && (
          <button
            type="button"
            onClick={() => onSelect({ kind: "all" })}
            className={cx(
              "ml-auto shrink-0 rounded-chip px-1.5 py-px text-micro font-medium text-info hover:underline",
              FOCUS_RING,
            )}
          >
            {tr(locale, "显示全部能力", "Show all capabilities")}
          </button>
        )}
      </div>
      <ul className="flex flex-col gap-0.5">
        {intent.map((clause) => {
          const summary = intentClauseSummary(features, clause.id);
          const on = selectedClause === clause.id;
          const first = featuresForIntent(features, {
            kind: "clause",
            clause_id: clause.id,
          })[0];
          const detail = [
            clause.examples.length > 0
              ? `${tr(locale, "示例", "Examples")}: ${clause.examples.join("; ")}`
              : "",
            clause.counterexamples.length > 0
              ? `${tr(locale, "反例", "Counterexamples")}: ${clause.counterexamples.join("; ")}`
              : "",
          ]
            .filter(Boolean)
            .join("\n");
          return (
            <li key={clause.id} className="min-w-0">
              <button
                type="button"
                aria-pressed={on}
                data-root-intent-clause={clause.id}
                title={detail || undefined}
                onClick={() => {
                  onSelect(on ? { kind: "all" } : { kind: "clause", clause_id: clause.id });
                  if (!on && first) onFocusCapability(first.id);
                }}
                className={cx(
                  "flex w-full min-w-0 flex-wrap items-baseline gap-x-2 gap-y-1 rounded-control px-2 py-1 text-left transition-colors",
                  on ? "bg-surface-selected" : "hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <span className="shrink-0 rounded-chip bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground">
                  {clause.id}
                </span>
                <span className="min-w-0 flex-1 text-caption text-foreground">
                  {clause.statement}
                </span>
                <span className="tnum shrink-0 text-micro text-muted-foreground">
                  {tr(
                    locale,
                    `${summary.total} 能力 · ${summary.verified} 已验证 · ${summary.live} 已上线`,
                    `${summary.total} ${summary.total === 1 ? "capability" : "capabilities"} · ${summary.verified} verified · ${summary.live} live`,
                  )}
                </span>
              </button>
            </li>
          );
        })}
      </ul>
    </section>
  );
}

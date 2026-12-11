// The system friction book (objective 680), drawn once for both pages: the
// scorecard's scopes and the grading page read the same `/api/*` object, so
// they share one rule for the tax, the buckets and their words. Strictly
// read-only: it renders what the server counted, and nothing else.
//
// The book is orthogonal to the agents' one: a task that met a friction and
// still passed first time shows up here, never as a rework or a demotion.

import { MessageSquareText } from "lucide-react";

import { openMasterWithContext } from "../../masterContext";
import { SectionLabel } from "../fleet/bits";
import { cx, tr, useLocale } from "../ui";
import {
  frictionBucketLabel,
  frictionBucketText,
  hasSystemFriction,
  systemFrictionText,
} from "../../systemFriction.ts";
import type { SystemFriction } from "../../systemFriction.ts";

/** 「系统摩擦 Top N」: the tax over judged tasks, then each bucket's
 * incidents, tasks and wasted time, longest bar to the busiest bucket.
 * Renders nothing when the book says nothing at all. */
export function SystemFrictionPanel({ friction }: { friction: SystemFriction }) {
  const { locale } = useLocale();
  if (!hasSystemFriction(friction)) return null;
  const summary = systemFrictionText(friction, locale);
  const busiest = friction.top[0]?.incidents ?? 0;

  return (
    <section aria-label={tr(locale, "系统摩擦", "System friction")} className="min-w-0">
      <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-1">
        <SectionLabel>{tr(locale, "系统摩擦 Top N", "System friction · Top N")}</SectionLabel>
        {summary && (
          <span className="min-w-0 text-caption text-muted-foreground">{summary}</span>
        )}
      </div>
      {friction.top.length === 0 ? (
        <p className="mt-1 text-caption text-muted-foreground">
          {tr(locale, "本窗口没有系统摩擦。", "No system friction in this window.")}
        </p>
      ) : (
        <ul className="mt-1.5 flex min-w-0 flex-col gap-1">
          {friction.top.map((total) => (
            <li key={total.bucket} className="flex min-w-0 items-center gap-2">
              <span
                className="min-w-0 flex-1 truncate text-caption text-foreground"
                title={frictionBucketLabel(total.bucket, locale)}
              >
                {frictionBucketLabel(total.bucket, locale)}
              </span>
              <span className="tnum shrink-0 text-caption text-muted-foreground">
                {frictionBucketText(total, locale)}
              </span>
              <button
                type="button"
                onClick={() =>
                  openMasterWithContext({
                    kind: "friction",
                    bucket: total.bucket,
                    remediation: frictionBucketText(total, locale),
                  })
                }
                title={tr(
                  locale,
                  `带着这个摩擦桶的上下文问主控：${frictionBucketLabel(total.bucket, locale)}`,
                  `Ask Master about this friction bucket: ${frictionBucketLabel(total.bucket, locale)}`,
                )}
                aria-label={tr(locale, "问主控", "Ask Master")}
                className={cx(
                  "grid size-6 shrink-0 place-items-center rounded-chip text-faint-foreground hover:bg-surface-hover hover:text-foreground",
                  "focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
                )}
              >
                <MessageSquareText size={11} aria-hidden="true" />
              </button>
              <span
                aria-hidden
                className="h-1.5 w-12 shrink-0 overflow-hidden rounded-full bg-muted sm:w-20"
              >
                <span
                  className="block h-full rounded-full bg-warning"
                  style={{
                    width: `${Math.max(Math.round((total.incidents / busiest) * 100), 6)}%`,
                  }}
                />
              </span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

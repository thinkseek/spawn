import { MessageSquareText } from "lucide-react";

import { relativeTime } from "../../format";
import { openMasterWithContext } from "../../masterContext";
import { SectionLabel } from "../fleet/bits";
import { Badge } from "../ui/badge";
import { FOCUS_RING, ProgressBar, cx, useLocale } from "../ui";
import {
  frictionBucketLabel,
  frictionBucketText,
  hasSystemFriction,
  systemFrictionText,
  type SystemFriction,
} from "../../systemFriction.ts";

export function SystemFrictionPanel({ friction }: { friction: SystemFriction }) {
  const { locale, t } = useLocale();
  if (!hasSystemFriction(friction)) return null;
  const summary = systemFrictionText(friction, locale);
  const busiest = friction.top[0]?.incidents ?? 0;

  return (
    <section aria-label={t("系统摩擦", "System friction")} className="min-w-0">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <SectionLabel>{t("系统摩擦 Top N", "System friction · Top N")}</SectionLabel>
        {summary && <span className="min-w-0 text-caption text-muted-foreground">{summary}</span>}
        {friction.incidents_24h !== null && (
          <Badge tone={friction.incidents_24h === 0 ? "success" : "warning"}>
            {t(`近 24h: ${friction.incidents_24h} 次`, `24h: ${friction.incidents_24h}`)}
          </Badge>
        )}
        {friction.last_incident_at_ms !== null && (
          <span className="text-micro text-faint-foreground">
            {t(`最近 ${relativeTime(friction.last_incident_at_ms, locale)}`, `last ${relativeTime(friction.last_incident_at_ms, locale)}`)}
          </span>
        )}
      </div>
      {friction.top.length === 0 ? (
        <p className="mt-1 text-caption text-muted-foreground">
          {t("本窗口没有系统摩擦。", "No system friction in this window.")}
        </p>
      ) : (
        <ul className="mt-1.5 flex min-w-0 flex-col gap-1.5">
          {friction.top.map((total) => {
            const label = frictionBucketLabel(total.bucket, locale);
            const text = frictionBucketText(total, locale);
            return (
              <li key={total.bucket} className="min-w-0">
                <div className="flex min-w-0 items-center gap-2">
                  <span className="min-w-0 flex-1 truncate text-caption text-foreground" title={label}>
                    {label}
                  </span>
                  {total.incidents_24h !== null && (
                    <Badge tone={total.incidents_24h === 0 ? "neutral" : "warning"}>
                      {`24h: ${total.incidents_24h}`}
                    </Badge>
                  )}
                  <span className="tnum shrink-0 text-caption text-muted-foreground">{text}</span>
                  <button
                    type="button"
                    onClick={() =>
                      openMasterWithContext({
                        kind: "friction",
                        bucket: total.bucket,
                        remediation: text,
                      })
                    }
                    title={t(
                      `带着这个摩擦桶的上下文问主控：${label}`,
                      `Ask Master about this friction bucket: ${label}`,
                    )}
                    aria-label={t("问主控", "Ask Master")}
                    className={cx(
                      "grid size-6 pointer-coarse:size-9 shrink-0 place-items-center rounded-chip text-faint-foreground hover:bg-surface-hover hover:text-foreground",
                      FOCUS_RING,
                    )}
                  >
                    <MessageSquareText size={11} aria-hidden="true" />
                  </button>
                  <ProgressBar
                    pct={Math.max(Math.round((total.incidents / busiest) * 100), 6)}
                    trackClass="h-1.5 w-12 shrink-0 bg-muted sm:w-20"
                    fillClass="bg-warning"
                  />
                </div>
                {total.latest_sample && (
                  <p className="truncate font-mono text-micro text-faint-foreground" title={total.latest_sample}>
                    {total.latest_sample}
                  </p>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

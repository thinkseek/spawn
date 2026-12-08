import { useEffect, useState } from "react";
import { AlertTriangle } from "lucide-react";

import { fetchGlobalAgents, peekGlobalAgents, postGlobalAgentAction } from "../../agentRuntimeApi";
import type { DiscoveredTerminal } from "../../agent-runtime/types";
import { formatMemBytes, type HardwareNode } from "../../hardware";
import {
  liveMutes,
  muteChoices,
  muteFor,
  readMutes,
  topOffenders,
  visiblePressures,
  writeMutes,
  type HostPressureKind,
  type HostPressureMuteChoice,
  type TopResourceOffender,
  type VisiblePressure,
} from "../../hostPressureMute";
import { Button } from "../aui/kit";
import { relativeTime } from "../../format";
import { tr, type Locale } from "../ui";

const AGENTS_REFRESH_MS = 15_000;

function browserStore(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

function kindText(kind: HostPressureKind, locale: Locale): string {
  switch (kind) {
    case "memory":
      return tr(locale, "内存", "Memory");
    case "cpu":
      return "CPU";
    case "disk":
      return tr(locale, "磁盘", "Disk");
  }
}

function choiceText(choice: HostPressureMuteChoice, locale: Locale): string {
  switch (choice) {
    case "until_clear":
      return tr(locale, "恢复前隐藏", "Hide until clear");
    case "one_hour":
      return tr(locale, "静音 1 小时", "Mute 1h");
    case "until_tomorrow_morning":
      return tr(locale, "静音到明早 9 点", "Mute until 9am");
  }
}

/** The agents list while some shown memory pressure is on a Linux node:
 * the cached answer at once, then a read every [`AGENTS_REFRESH_MS`]. */
function useAgentsWhile(needed: boolean): DiscoveredTerminal[] {
  const [agents, setAgents] = useState<DiscoveredTerminal[]>(() => peekGlobalAgents()?.agents ?? []);
  useEffect(() => {
    if (!needed) return;
    const controller = new AbortController();
    const read = () =>
      fetchGlobalAgents(false, controller.signal).then(
        (res) => {
          if (res.ok) setAgents(res.data.agents);
        },
        () => undefined,
      );
    void read();
    const timer = window.setInterval(() => void read(), AGENTS_REFRESH_MS);
    return () => {
      window.clearInterval(timer);
      controller.abort();
    };
  }, [needed]);
  return agents;
}

function OffenderRow({ offender, locale }: { offender: TopResourceOffender; locale: Locale }) {
  const [phase, setPhase] = useState<"idle" | "confirm" | "busy">("idle");
  const [result, setResult] = useState<string | null>(null);
  const stop = async () => {
    setPhase("busy");
    const res = await postGlobalAgentAction(offender.address, { action: "interrupt" }).catch(() => null);
    setPhase("idle");
    setResult(
      res?.ok
        ? tr(locale, "已发送中断", "Interrupt sent")
        : tr(locale, "中断失败（可能无权限或已退出）", "Interrupt failed (no permission or already gone)"),
    );
  };
  return (
    <li className="flex min-w-0 flex-wrap items-center gap-2" data-testid="pressure-offender">
      <span className="min-w-0 truncate font-medium text-foreground">{offender.label}</span>
      <span className="tnum text-muted-foreground">
        RSS {formatMemBytes(offender.rssBytes)} · pid {offender.pid}
      </span>
      {phase === "confirm" ? (
        <>
          <Button size="sm" variant="destructive" onClick={() => void stop()}>
            {tr(locale, `确认中断 ${offender.label}`, `Confirm interrupt ${offender.label}`)}
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setPhase("idle")}>
            {tr(locale, "取消", "Cancel")}
          </Button>
        </>
      ) : (
        <Button
          size="sm"
          variant="secondary"
          loading={phase === "busy"}
          onClick={() => {
            setResult(null);
            setPhase("confirm");
          }}
        >
          {tr(locale, "止损中断", "Interrupt")}
        </Button>
      )}
      {result && (
        <span role="status" className="text-muted-foreground">
          {result}
        </span>
      )}
    </li>
  );
}

/**
 * Issue #621: one row per severe pressure episode no mute on this device
 * silences. A mute is made from the row as rendered, so it covers that
 * `(node, kind)` (and, hiding until clear, that episode) and nothing that
 * appeared since. On a Linux node under memory pressure the heaviest agents
 * are named, each with a confirmed interrupt through the existing guarded
 * agent action.
 */
export function HostPressureBanner({
  nodes,
  now,
  locale,
}: {
  nodes: readonly HardwareNode[];
  now: number;
  locale: Locale;
}) {
  const [mutes, setMutes] = useState(() => readMutes(browserStore()));
  const visible = visiblePressures(nodes, mutes, now);
  const nodeOf = (name: string) => nodes.find((n) => n.name === name);
  const agents = useAgentsWhile(
    visible.some((v) => {
      const node = nodeOf(v.node);
      return v.pressure.kind === "memory" && node?.os?.toLowerCase() === "linux";
    }),
  );
  if (visible.length === 0) return null;

  const mute = (item: VisiblePressure, choice: HostPressureMuteChoice) => {
    const next = muteFor(item.node, item.pressure, choice, Date.now());
    if (next === null) return;
    setMutes(writeMutes(browserStore(), [...liveMutes(mutes, nodes, Date.now()), next]));
  };

  return (
    <section
      role="alert"
      aria-label={tr(locale, "主机资源压力", "Host pressure")}
      data-testid="host-pressure-banner"
      className="flex min-w-0 flex-col gap-2 rounded-card border border-destructive/30 bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
    >
      {visible.map((item) => {
        const node = nodeOf(item.node);
        const offenders = node ? topOffenders(node, item.pressure.kind, agents) : [];
        const since = item.pressure.severeSinceMs;
        return (
          <div key={`${item.node}:${item.pressure.kind}`} className="flex min-w-0 flex-col gap-1.5" data-testid="pressure-item">
            <div className="flex min-w-0 flex-wrap items-center gap-2">
              <AlertTriangle size={14} aria-hidden="true" className="shrink-0" />
              <span className="min-w-0 font-medium">
                {tr(
                  locale,
                  `${item.node} ${kindText(item.pressure.kind, locale)}严重压力`,
                  `${item.node}: severe ${kindText(item.pressure.kind, locale).toLowerCase()} pressure`,
                )}
              </span>
              <span className="tnum text-muted-foreground">
                {since === null
                  ? tr(locale, "开始时间未知", "start unknown")
                  : tr(locale, `开始于 ${relativeTime(since, locale, now)}`, `began ${relativeTime(since, locale, now)}`)}
              </span>
              <span className="ml-auto flex flex-wrap gap-1">
                {muteChoices(item.pressure).map((choice) => (
                  <Button key={choice} size="sm" variant="ghost" onClick={() => mute(item, choice)}>
                    {choiceText(choice, locale)}
                  </Button>
                ))}
              </span>
            </div>
            {offenders.length > 0 && (
              <ul
                aria-label={tr(locale, "最耗内存的 Agent", "Heaviest agents")}
                className="flex min-w-0 flex-col gap-1 pl-5"
              >
                {offenders.map((offender) => (
                  <OffenderRow key={offender.address} offender={offender} locale={locale} />
                ))}
              </ul>
            )}
          </div>
        );
      })}
    </section>
  );
}

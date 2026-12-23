import { useState } from "react";
import { AlertTriangle } from "lucide-react";

import { postGlobalAgentAction } from "../../agentRuntimeApi";
import { fetchGlobalAgents, peekGlobalAgents } from "../../globalAgents";
import type { DiscoveredTerminal } from "../../agent-runtime/types";
import { browserStorage } from "../../browserStorage";
import { formatMemBytes, type HardwareNode } from "../../hardware";
import { useVisiblePoll } from "../../hooks/useCommon";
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

const KIND_TEXT: Record<HostPressureKind, readonly [string, string]> = {
  memory: ["内存", "Memory"],
  cpu: ["CPU", "CPU"],
  disk: ["磁盘", "Disk"],
};

const CHOICE_TEXT: Record<HostPressureMuteChoice, readonly [string, string]> = {
  until_clear: ["恢复前隐藏", "Hide until clear"],
  one_hour: ["静音 1 小时", "Mute 1h"],
  until_tomorrow_morning: ["静音到明早 9 点", "Mute until 9am"],
};

function OffenderRow({
  offender,
  locale,
  canMutate,
}: {
  offender: TopResourceOffender;
  locale: Locale;
  canMutate: boolean;
}) {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const [phase, setPhase] = useState<"idle" | "confirm" | "busy">("idle");
  const [result, setResult] = useState<string | null>(null);
  const stop = async () => {
    setPhase("busy");
    const res = await postGlobalAgentAction(offender.address, { action: "interrupt" }).catch(() => null);
    setPhase("idle");
    setResult(
      res?.ok
        ? t("已发送中断", "Interrupt sent")
        : t("中断失败（可能无权限或已退出）", "Interrupt failed (no permission or already gone)"),
    );
  };
  return (
    <li className="flex min-w-0 flex-wrap items-center gap-2" data-testid="pressure-offender">
      <span className="min-w-0 truncate font-medium text-foreground">{offender.label}</span>
      <span className="tnum text-muted-foreground">
        RSS {formatMemBytes(offender.rssBytes)} · pid {offender.pid}
      </span>
      {canMutate && (phase === "confirm" ? (
        <>
          <Button size="sm" variant="destructive" onClick={() => void stop()}>
            {t(`确认中断 ${offender.label}`, `Confirm interrupt ${offender.label}`)}
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setPhase("idle")}>
            {t("取消", "Cancel")}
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
          {t("止损中断", "Interrupt")}
        </Button>
      ))}
      {result && <span role="status" className="text-muted-foreground">{result}</span>}
    </li>
  );
}

export function HostPressureBanner(p: {
  nodes: readonly HardwareNode[];
  now: number;
  locale: Locale;
  canMutate?: boolean;
}) {
  const { nodes, now, locale, canMutate = true } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const [mutes, setMutes] = useState(() => readMutes(browserStorage()));
  const [agents, setAgents] = useState<DiscoveredTerminal[]>(() => peekGlobalAgents()?.agents ?? []);
  const visible = visiblePressures(nodes, mutes, now);
  const nodeOf = (name: string) => nodes.find((n) => n.name === name);
  const needAgents = visible.some(
    (v) => v.pressure.kind === "memory" && nodeOf(v.node)?.os?.toLowerCase() === "linux",
  );
  useVisiblePoll(
    needAgents,
    15_000,
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (res.ok) setAgents(res.data.agents);
    },
    [],
  );
  if (visible.length === 0) return null;

  const mute = (item: VisiblePressure, choice: HostPressureMuteChoice) => {
    const next = muteFor(item.node, item.pressure, choice, Date.now());
    if (next === null) return;
    setMutes(writeMutes(browserStorage(), [...liveMutes(mutes, nodes, Date.now()), next]));
  };

  return (
    <section
      role="alert"
      aria-label={t("主机资源压力", "Host pressure")}
      data-testid="host-pressure-banner"
      className="flex min-w-0 flex-col gap-2 rounded-card border border-destructive/30 bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
    >
      {visible.map((item) => {
        const node = nodeOf(item.node);
        const offenders = node ? topOffenders(node, item.pressure.kind, agents) : [];
        const since = item.pressure.severeSinceMs;
        const kind = tr(locale, ...KIND_TEXT[item.pressure.kind]);
        return (
          <div key={`${item.node}:${item.pressure.kind}`} className="flex min-w-0 flex-col gap-1.5" data-testid="pressure-item">
            <div className="flex min-w-0 flex-wrap items-center gap-2">
              <AlertTriangle size={14} aria-hidden="true" className="shrink-0" />
              <span className="min-w-0 font-medium">
                {t(`${item.node} ${kind}严重压力`, `${item.node}: severe ${kind.toLowerCase()} pressure`)}
              </span>
              <span className="tnum text-muted-foreground">
                {since === null
                  ? t("开始时间未知", "start unknown")
                  : t(`开始于 ${relativeTime(since, locale, now)}`, `began ${relativeTime(since, locale, now)}`)}
              </span>
              <span className="ml-auto flex flex-wrap gap-1">
                {muteChoices(item.pressure).map((choice) => (
                  <Button key={choice} size="sm" variant="ghost" onClick={() => mute(item, choice)}>
                    {tr(locale, ...CHOICE_TEXT[choice])}
                  </Button>
                ))}
              </span>
            </div>
            {offenders.length > 0 && (
              <ul aria-label={t("最耗内存的 Agent", "Heaviest agents")} className="flex min-w-0 flex-col gap-1 pl-5">
                {offenders.map((offender) => (
                  <OffenderRow key={offender.address} offender={offender} locale={locale} canMutate={canMutate} />
                ))}
              </ul>
            )}
          </div>
        );
      })}
    </section>
  );
}

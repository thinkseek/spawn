import { MotionConfig, motion, useMotionValueEvent, useReducedMotion, useTransform } from "motion/react";
import { useState } from "react";

import { useStorePoll, type PollResult } from "../../storePoll";
import type { Fleet } from "../../fleet";
import { clockTime } from "../../format";
import { focusObjective, fetchDashboard, peekDashboard, type RsiMission } from "../../rsi";
import { REPLAY_HOURS, REPLAY_SPEEDS, missionLastLanding, type Mode, type Stage, type Tone } from "../../show";
import { FilterChips, cx, tr, useLocale, type Locale } from "../ui";
import { COLUMNS, PLACE_SPECS, TONE_COLOR, TONE_LABEL, localizeShowAgentLabel } from "./layout";
import { Scene } from "./Scene";
import { useShowFeed, type ShowFeed, type ShowNumbers } from "./useShowFeed";

export function ShowView({ fleet, present }: { fleet: PollResult<Fleet>; present: boolean }) {
  const [mode, setMode] = useState<Mode>(() =>
    new URLSearchParams(window.location.hash.split("?")[1] ?? "").has("replay") ? "replay" : "live",
  );
  const [speed, setSpeed] = useState<number>(30);
  const [hours, setHours] = useState<number>(3);
  const reduced = useReducedMotion() ?? false;
  const feed = useShowFeed({ mode, speed, hours, fleetAgents: fleet.data?.agents ?? null });
  const missions = useStorePoll("show-missions", fetchDashboard, 15_000, { initial: peekDashboard });

  return (
    <MotionConfig reducedMotion="user">
      <main className="relative flex min-h-0 min-w-0 flex-1 flex-col gap-4 overflow-y-auto bg-page-canvas sm:block sm:overflow-hidden">
        <div className="show-topology-stage absolute inset-0 hidden sm:block">
          <Scene stage={feed.stage} marks={feed.marks} reduced={reduced} onMarkDone={feed.removeMark} />
        </div>
        <Numbers numbers={feed.numbers} />
        <MobileTopology stage={feed.stage} />
        <div
          className={cx(
            "flex flex-col gap-3 px-4 pb-5 sm:pointer-events-none sm:absolute sm:inset-x-6 sm:bottom-5 sm:px-0 sm:pb-0 lg:flex-row lg:items-end lg:justify-between",
            present && "opacity-60 hover:opacity-100 focus-within:opacity-100 pointer-coarse:opacity-100",
          )}
        >
          <Missions missions={missions.data?.missions ?? []} numbers={feed.numbers} />
          <div className="pointer-events-auto flex min-w-0 flex-col items-start gap-2 sm:items-end lg:ml-auto">
            <Key />
            <TimeControl
              feed={feed}
              mode={mode}
              speed={speed}
              hours={hours}
              onMode={setMode}
              onSpeed={setSpeed}
              onHours={setHours}
            />
          </div>
        </div>
      </main>
    </MotionConfig>
  );
}

function MobileTopology({ stage }: { stage: Stage }) {
  const { locale, t } = useLocale();
  const [showAllCompute, setShowAllCompute] = useState(false);
  const agents = Object.values(stage.agents);
  const supervisor = agents.find((a) => a.role === "supervisor") ?? null;
  const computeAgents = agents
    .filter((a) => a.role !== "supervisor")
    .sort((a, b) => Number(b.running) - Number(a.running) || a.label.localeCompare(b.label));
  const runningCompute = computeAgents.filter((a) => a.running).length;
  const visibleCompute = showAllCompute ? computeAgents : computeAgents.slice(0, 16);
  const hiddenCompute = computeAgents.length - visibleCompute.length;
  const controlPlaces = Object.values(PLACE_SPECS).filter((p) => p.shape === "control");
  const storagePlaces = Object.values(PLACE_SPECS).filter((p) => p.shape === "storage");
  const groups = [
    {
      key: COLUMNS[0].label,
      title: t(COLUMNS[0].labelZh, COLUMNS[0].label),
      total: (supervisor ? 1 : 0) + controlPlaces.length,
      summary: null as string | null,
      hidden: 0,
      items: [
        ...(supervisor
          ? [{ id: supervisor.agentId, label: localizeShowAgentLabel(supervisor, locale), running: supervisor.running }]
          : []),
        ...controlPlaces.map((p) => ({ id: p.label, label: t(p.labelZh, p.label), running: null as boolean | null })),
      ],
    },
    {
      key: COLUMNS[1].label,
      title: t(COLUMNS[1].labelZh, COLUMNS[1].label),
      total: computeAgents.length,
      summary: computeAgents.length > 0 ? t(`${runningCompute} 运行 / ${computeAgents.length} 总`, `${runningCompute} live / ${computeAgents.length}`) : null,
      hidden: hiddenCompute,
      items: visibleCompute.map((a) => ({ id: a.agentId, label: localizeShowAgentLabel(a, locale), running: a.running })),
    },
    {
      key: COLUMNS[2].label,
      title: t(COLUMNS[2].labelZh, COLUMNS[2].label),
      total: storagePlaces.length,
      summary: null as string | null,
      hidden: 0,
      items: storagePlaces.map((p) => ({ id: p.label, label: t(p.labelZh, p.label), running: null as boolean | null })),
    },
  ];
  return (
    <section
      data-testid="show-mobile-topology"
      aria-label={t("Spawn 实时拓扑", "Spawn live topology")}
      className="flex flex-col gap-2.5 px-4 sm:hidden"
    >
      {groups.map((g, idx) => (
        <div key={g.key} className="rounded-card border border-surface-border bg-surface p-3 shadow-hairline">
          <div className="mb-2 flex items-center justify-between gap-2">
            <h2 className="text-caption font-semibold text-foreground">{g.title}</h2>
            <span className="tnum text-micro text-faint-foreground">{g.summary ?? g.total}</span>
          </div>
          <div className={idx === 1 && g.items.length > 0 ? "max-h-44 overflow-y-auto" : undefined}>
            {g.items.length === 0 ? (
              <p className="text-caption text-faint-foreground">{t("暂无活跃节点", "No active nodes")}</p>
            ) : (
              <ul className="flex flex-wrap gap-1.5">
                {g.items.map((item) => (
                  <li
                    key={item.id}
                    className="inline-flex max-w-full items-center gap-1.5 rounded-chip border border-surface-border bg-inset px-2 py-1 text-caption text-foreground"
                  >
                    <span
                      aria-hidden="true"
                      className={cx(
                        "size-2 shrink-0 rounded-full",
                        item.running === true
                          ? "bg-success"
                          : item.running === false
                            ? "bg-idle-mark"
                            : "bg-info",
                      )}
                    />
                    <span className="truncate">{item.label}</span>
                    {item.running !== null && (
                      <span className="shrink-0 text-micro text-muted-foreground">
                        {item.running ? t("运行中", "live") : t("待命", "idle")}
                      </span>
                    )}
                  </li>
                ))}
                {g.hidden > 0 && (
                  <li>
                    <button type="button" onClick={() => setShowAllCompute(true)} className="sp-touch-hit inline-flex h-6 items-center rounded-control border border-surface-border bg-surface px-2.5 text-micro font-medium text-muted-foreground hover:text-foreground pointer-coarse:h-7">
                      {t(`+${g.hidden} 更多`, `+${g.hidden} more`)}
                    </button>
                  </li>
                )}
              </ul>
            )}
          </div>
        </div>
      ))}
    </section>
  );
}

function Numbers({ numbers }: { numbers: ShowNumbers }) {
  const { t } = useLocale();
  const items: [string, string][] = [
    [String(numbers.running), t("运行中 Agent", "agents running")],
    [String(numbers.perMinute), t("事件 / 分钟", "events / min")],
    [String(numbers.landed), t("今日落地", "landed today")],
  ];
  if (numbers.passRate !== null) {
    items.push([`${Math.round(numbers.passRate * 100)}%`, t("门禁通过率", "gate pass rate")]);
  }
  return (
    <dl
      className={cx(
        "grid gap-y-3 px-4 pt-4 sm:pointer-events-none sm:absolute sm:top-6 sm:left-8 sm:flex sm:flex-wrap sm:gap-x-14 sm:gap-y-4 sm:p-0",
        items.length === 3 ? "grid-cols-3 gap-x-3" : "grid-cols-2 gap-x-6",
      )}
    >
      {items.map(([value, label]) => (
        <div key={label} className="flex flex-col-reverse">
          <dt className="mt-1 text-caption text-muted-foreground">{label}</dt>
          <dd className="text-display font-light tracking-tight text-foreground">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function missionName(mission: RsiMission, locale: Locale): string {
  const resident = mission.resident?.name;
  if (resident === "rsi") return "Spawn";
  if (resident === "supply") return "Supply PA";
  return mission.text?.split("\n")[0]?.slice(0, 40) || tr(locale, `项目 #${mission.id}`, `mission ${mission.id}`);
}

function openObjective(mission: RsiMission) {
  const focus = focusObjective(mission);
  return focus?.status === "open"
    ? focus
    : (mission.objectives.find((o) => o.id === mission.next_objective) ?? null);
}

function landedText(at: number | null, now: number, locale: Locale): string {
  if (at === null) return tr(locale, "尚无落地记录", "no landing yet");
  const minutes = Math.max(0, Math.round((now - at) / 60_000));
  const clock = clockTime(at).slice(0, 5);
  if (minutes < 1) return tr(locale, `刚刚落地 · ${clock}`, `landed just now · ${clock}`);
  return tr(
    locale,
    `${minutes < 120 ? `${minutes} 分钟前` : `${Math.round(minutes / 60)} 小时前`}落地 · ${clock}`,
    `landed ${minutes < 120 ? `${minutes}m` : `${Math.round(minutes / 60)}h`} ago · ${clock}`,
  );
}

function Missions({ missions, numbers }: { missions: RsiMission[]; numbers: ShowNumbers }) {
  const { locale, t } = useLocale();
  if (missions.length === 0) return <div aria-hidden="true" className="min-h-[64px] sm:hidden" />;
  return (
    <div className="pointer-events-none flex min-w-0 flex-wrap gap-x-8 gap-y-2 lg:max-w-[60%]">
      {missions.slice(0, 3).map((mission) => {
        const open = openObjective(mission)?.title ?? null;
        return (
          <div key={mission.id} className="min-w-0 max-w-[18rem]">
            <div className="text-body font-medium text-foreground">{missionName(mission, locale)}</div>
            <div className="truncate text-caption text-muted-foreground">
              {open
                ? t(`进行中目标：${open}`, `open: ${open}`)
                : mission.halted
                  ? t("已阻断", "halted")
                  : t("暂无进行中目标", "no open objective")}
            </div>
            <div className="tnum text-caption text-faint-foreground">
              {landedText(missionLastLanding(mission, numbers.landings, numbers.at), numbers.at, locale)}
            </div>
          </div>
        );
      })}
    </div>
  );
}

const KEY_TONES: Tone[] = ["commit", "command", "task", "landing", "trace"];
const HOUR_OPTS = REPLAY_HOURS.map((h) => ({ id: h, label: `${h}h` }));
const SPEED_OPTS = REPLAY_SPEEDS.map((s) => ({ id: s, label: `${s}×` }));

function Key() {
  const { t } = useLocale();
  return (
    <ul className="flex flex-wrap justify-start gap-x-4 gap-y-1 text-micro text-faint-foreground sm:justify-end">
      {KEY_TONES.map((tone) => (
        <li key={tone} className="flex items-center gap-1.5">
          <span className="size-2 rounded-full" style={{ background: TONE_COLOR[tone] }} />
          {t(...TONE_LABEL[tone])}
        </li>
      ))}
    </ul>
  );
}

function TimeControl(p: {
  feed: ShowFeed;
  mode: Mode;
  speed: number;
  hours: number;
  onMode: (mode: Mode) => void;
  onSpeed: (speed: number) => void;
  onHours: (hours: number) => void;
}) {
  const { feed, mode, speed, hours } = p;
  const { t } = useLocale();
  const [now, setNow] = useState<number | null>(null);
  useMotionValueEvent(feed.clock, "change", (value) => {
    const second = Math.floor(value / 1000) * 1000;
    if (second !== now) setNow(second);
  });
  const span = feed.span;
  const progress = useTransform(feed.clock, (value) =>
    span && span.to > span.from
      ? Math.min(1, Math.max(0, (value - span.from) / (span.to - span.from)))
      : 0,
  );
  const modeOpts: ReadonlyArray<{ id: Mode; label: string }> = [
    { id: "live", label: t("实时", "live") },
    { id: "replay", label: t("回放", "replay") },
  ];
  const modeLabel = mode === "live" ? t("实时", "live") : t("回放", "replay");
  const status =
    feed.status === "loading"
      ? mode === "replay"
        ? t(`正在加载近 ${hours} 小时…`, `loading the last ${hours}h…`)
        : t("连接中…", "connecting…")
      : feed.status === "error" || feed.error
        ? t("事件日志暂不可达", "event log unreachable")
        : null;
  return (
    <div className="flex max-w-full flex-col items-start gap-1.5 sm:items-end">
      <div className="flex flex-wrap items-center justify-start gap-2 sm:justify-end sm:gap-3">
        <span className="tnum text-micro text-faint-foreground">
          {status ?? `${modeLabel} · ${clockTime(now)}`}
        </span>
        <FilterChips label={t("模式", "Mode")} options={modeOpts} value={mode} onChange={p.onMode} />
        {mode === "replay" && (
          <>
            <FilterChips
              label={t("时间窗", "Window")}
              options={HOUR_OPTS}
              value={hours as (typeof REPLAY_HOURS)[number]}
              onChange={p.onHours}
            />
            <FilterChips
              label={t("倍速", "Speed")}
              options={SPEED_OPTS}
              value={speed as (typeof REPLAY_SPEEDS)[number]}
              onChange={p.onSpeed}
            />
          </>
        )}
      </div>
      {mode === "replay" && (
        <div className="h-px w-56 bg-foreground/[0.06]">
          <motion.div
            className="h-px origin-left bg-muted-foreground/60"
            style={{ scaleX: progress }}
          />
        </div>
      )}
    </div>
  );
}

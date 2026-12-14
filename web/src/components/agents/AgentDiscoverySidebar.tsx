import { Bot, ExternalLink, Search, SquareTerminal } from "lucide-react";
import { useRef, type ReactNode } from "react";
import { terminalMachine } from "../../agentAttach.ts";
import {
  compareTerminalListOrder,
  type ReadState,
  type Roster,
  type RosterAgent,
} from "../../agentRoster.ts";
import { formatRssKib, visibleAgentsForRole, type DiscoveredTerminal } from "../../agentRuntime.ts";
import { statusSince, statusWords, type StatusTone } from "../../agentStatus.ts";
import { relativeTime } from "../../format.ts";
import { useDelayedStatus } from "../../hooks/useCommon.ts";
import { useShiftGuard } from "../../shiftGuard.ts";
import { currentToolText, shortAgentId } from "../../home.ts";
import type { Locale } from "../../i18n.ts";
import { hashFor } from "../../navigation.ts";
import type { SessionRole } from "../../token.ts";
import {
  CAPS_LABEL,
  EmptyState,
  FOCUS_RING_INSET,
  FilterChips,
  NoticeBanner,
  StartTruncatedPath,
  cx,
  tr,
} from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";
import { Skeleton } from "../ui/skeleton";
import {
  isObserveOnlyTerminal,
  stripTerminalMachine,
  terminalControlBadge,
  terminalSidebarRow,
  type OriginFilter,
} from "./agentConsoleHelpers";

export interface AgentDiscoverySidebarProps {
  role: SessionRole;
  locale: Locale;
  showListOnMobile: boolean;
  query: string;
  onQueryChange: (next: string) => void;
  originFilter: OriginFilter;
  onOriginFilterChange: (next: OriginFilter) => void;
  rawAgents: readonly DiscoveredTerminal[];
  roster: Roster;
  terminalsRead: ReadState;
  visibleAgents: readonly DiscoveredTerminal[];
  selectedAddress: string | null;
  includeAll: boolean;
  isReadOnly: boolean;
  onSelectTerminal: (address: string) => void;
  onOpenAgent: (sessionId: string) => void;
}

const STATUS_TONE: Record<StatusTone, BadgeTone> = {
  success: "success",
  info: "info",
  warning: "warning",
  muted: "neutral",
};
const HOVER_PR = "group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7";

function ReadFailure(p: { read: Extract<ReadState, { kind: "failed" }>; locale: Locale }) {
  const ago = p.read.lastReadAtMs === null ? null : relativeTime(p.read.lastReadAtMs, p.locale);
  return (
    <NoticeBanner tone="fail" role="alert" className="mb-2 border-0">
      {p.read.why} ·{" "}
      {ago === null
        ? tr(p.locale, "还没有读到过", "never read yet")
        : p.read.shown
          ? tr(p.locale, `下面是 ${ago} 读到的`, `what is shown was read ${ago}`)
          : tr(p.locale, `上次读到是 ${ago}`, `last read ${ago}`)}
    </NoticeBanner>
  );
}

const SkeletonList = (p: { count: number; height: number; label: string; className?: string }) => (
  <div aria-busy="true" aria-label={p.label} className={cx("space-y-1.5 px-1", p.className)}>
    {Array.from({ length: p.count }, (_, i) => (
      <Skeleton key={i} width="100%" height={p.height} radius={8} />
    ))}
  </div>
);

function SidebarItemRow(p: {
  selected: boolean;
  address?: string;
  standaloneAddress?: string;
  locale: Locale;
  title: string;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <li className="group relative">
      <button
        type="button"
        onClick={p.onClick}
        aria-current={p.selected ? "true" : undefined}
        data-agent-row-address={p.address}
        title={p.title}
        className={cx(
          "flex min-h-11 w-full min-w-0 flex-col gap-0.5 rounded-control px-2.5 py-2",
          "text-left transition-colors",
          FOCUS_RING_INSET,
          p.selected ? "bg-surface-selected shadow-hairline" : "hover:bg-surface-hover",
        )}
      >
        {p.children}
      </button>
      {p.standaloneAddress && (
        <a
          href={hashFor({ view: "terminal", detail: p.standaloneAddress })}
          aria-label={tr(
            p.locale,
            `独立界面打开 ${p.standaloneAddress}`,
            `Open ${p.standaloneAddress} standalone`,
          )}
          title={tr(p.locale, "独立界面打开", "Open standalone terminal")}
          className={cx(
            "absolute right-1.5 bottom-1.5 inline-flex size-6 items-center justify-center",
            "rounded-control text-faint-foreground opacity-0 transition-opacity",
            "hover:bg-surface-hover hover:text-foreground group-hover:opacity-100",
            "group-focus-within:opacity-100 focus-visible:opacity-100 pointer-coarse:opacity-75",
            FOCUS_RING_INSET,
          )}
        >
          <ExternalLink size={12} aria-hidden="true" />
        </a>
      )}
    </li>
  );
}

function RosterAgentRow(p: { entry: RosterAgent; locale: Locale; selected: boolean; onOpen: () => void }) {
  const { entry, locale } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const { agent, terminal } = entry;
  const words = statusWords(agent.status, locale);
  const since = statusSince(agent.status);
  const machine = terminal ? terminal.machine?.trim() || terminalMachine(terminal.address) : null;
  const addrText = terminal
    ? machine
      ? `${machine} · ${stripTerminalMachine(terminal.address, machine)}`
      : terminal.address
    : null;
  const control =
    terminal && isObserveOnlyTerminal(terminal) ? terminalControlBadge(terminal, locale) : null;
  const kind = agent.status?.kind ?? null;
  const remote = agent.remote;
  const residentName =
    remote?.resident_name || /^agent_resident_(.+)$/.exec(agent.agent_id)?.[1] || null;
  const roleTag = remote
    ? residentName
      ? t(`常驻 · ${residentName}`, `resident · ${residentName}`)
      : t("临时工作线程", "ephemeral worker")
    : null;
  const remoteNode = remote
    ? [remote.node, [remote.engine, remote.model].filter(Boolean).join("/")]
        .filter(Boolean)
        .join(" · ")
    : null;
  const detailText = remote
    ? remote.task_title || agent.task_title || agent.label || words.reason
    : kind === "idle"
      ? null
      : kind === "working"
        ? currentToolText(agent.activity)
        : words.reason;
  const footerLeft = addrText ?? remoteNode;
  const needsFooter = footerLeft !== null || since !== null || kind === "needs_owner";
  const tooltip = [
    agent.agent_id,
    roleTag,
    `${words.label}: ${words.reason}`,
    remote?.job_id ? `${t("远端作业", "remote job")} ${remote.job_id}` : null,
    words.action,
    terminal ? `${terminal.address} · ${terminalControlBadge(terminal, locale).hint}` : null,
  ]
    .filter(Boolean)
    .join(" · ");

  return (
    <SidebarItemRow
      selected={p.selected}
      address={terminal?.address}
      standaloneAddress={terminal?.address}
      locale={locale}
      title={tooltip}
      onClick={p.onOpen}
    >
      <div
        className={cx(
          "flex min-w-0 items-center gap-1.5",
          terminal && !needsFooter && detailText === null && HOVER_PR,
        )}
      >
        <Bot size={13} aria-hidden="true" className="shrink-0 text-muted-foreground" />
        <span
          className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground"
          title={agent.agent_id}
        >
          {shortAgentId(agent.agent_id)}
        </span>
        {roleTag && (
          <span
            className="shrink-0 rounded px-1 py-px text-micro text-faint-foreground ring-1 ring-inset ring-surface-border"
            title={roleTag}
          >
            {roleTag}
          </span>
        )}
        {control && (
          <span className="shrink-0 text-micro text-faint-foreground" title={control.hint}>
            {control.label}
          </span>
        )}
        <Badge
          tone={STATUS_TONE[words.tone]}
          dot
          live={kind === "working"}
          className="shrink-0"
          title={agent.session_id}
        >
          {words.label}
        </Badge>
      </div>
      {detailText !== null && (
        <div
          className={cx(
            "text-caption",
            kind === "needs_owner"
              ? "line-clamp-2 text-warning"
              : "truncate text-muted-foreground",
            terminal && !needsFooter && HOVER_PR,
          )}
        >
          {detailText}
        </div>
      )}
      {needsFooter && (
        <div className={cx("flex min-w-0 items-center gap-1.5 text-micro", terminal && HOVER_PR)}>
          {footerLeft ? (
            <span className="min-w-0 flex-1 truncate font-mono text-faint-foreground">
              {footerLeft}
            </span>
          ) : kind === "needs_owner" ? (
            <span className="min-w-0 flex-1 truncate font-medium text-warning">
              {words.action}
            </span>
          ) : (
            <span className="min-w-0 flex-1" />
          )}
          {since !== null && (
            <span className="tnum shrink-0 text-faint-foreground">
              {relativeTime(since, locale)}
            </span>
          )}
        </div>
      )}
    </SidebarItemRow>
  );
}

export function AgentDiscoverySidebar(p: AgentDiscoverySidebarProps) {
  const { role, locale, rawAgents, roster, terminalsRead, visibleAgents, selectedAddress, includeAll, isReadOnly } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const orderedTerminals = [...visibleAgents].sort(compareTerminalListOrder);
  const terminalList = useRef<HTMLUListElement>(null);
  useShiftGuard(terminalList, orderedTerminals.map((item) => item.address).join("\n"));
  const discovering = useDelayedStatus(
    "terminals",
    terminalsRead.kind === "reading" && rawAgents.length === 0 ? true : null,
  );
  const filters: [OriginFilter, string][] = [
    ["all", `${t("全部", "All")} (${visibleAgentsForRole(rawAgents, role).length})`],
    ["spawn_managed", t("Spawn 受管", "Spawn")],
    ...(role.kind !== "viewer" ? [["external", t("外部终端", "External")] as [OriginFilter, string]] : []),
  ];
  const agentsFailure = roster.agentsRead.kind === "failed" ? roster.agentsRead : null;

  return (
    <section
      aria-label={t("终端列表", "Terminals")}
      className={cx(
        "min-h-0 flex-col border-surface-border bg-app-shell md:w-72 md:shrink-0 md:border-r lg:w-80",
        p.showListOnMobile ? "flex flex-1 md:flex-none" : "hidden md:flex",
      )}
    >
      <div className="shrink-0 space-y-2 border-b border-surface-border p-3">
        <div className="relative">
          <Search
            size={13}
            aria-hidden="true"
            className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint-foreground"
          />
          <input
            type="search"
            value={p.query}
            onChange={(e) => p.onQueryChange(e.target.value)}
            placeholder={t("筛选地址、名称、目录或引擎…", "Filter by address, name, dir or engine…")}
            aria-label={t("筛选发现的全局终端", "Filter terminals")}
            className={cx(
              "h-9 w-full rounded-control border border-surface-border bg-surface pr-2.5 pl-8",
              "text-label text-foreground placeholder:text-faint-foreground pointer-coarse:h-11",
              FOCUS_RING_INSET,
            )}
          />
        </div>
        <FilterChips
          label={t("按来源筛选", "Filter by origin")}
          value={p.originFilter}
          onChange={p.onOriginFilterChange}
          itemClassName="pointer-coarse:h-10"
          options={filters.map(([id, label]) => ({ id, label }))}
        />
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-2">
        <section aria-label={t("智能体", "Agents")} className="mb-3">
          <h2 className={cx("px-1 pb-1 font-semibold tracking-wide", CAPS_LABEL)}>
            {t("智能体", "Agents")}
            {roster.agents !== null && ` (${roster.agents.length})`}
          </h2>
          {agentsFailure && <ReadFailure read={agentsFailure} locale={locale} />}
          {roster.agents === null ? (
            !agentsFailure && (
              <SkeletonList count={3} height={54} label={t("正在读取智能体…", "Reading the agents…")} />
            )
          ) : roster.agents.length === 0 ? (
            <p className="px-1 text-caption text-faint-foreground">
              {t("没有匹配的智能体", "No matching agents")}
            </p>
          ) : (
            <ul className="space-y-1">
              {roster.agents.map((entry) => (
                <RosterAgentRow
                  key={entry.agent.session_id}
                  entry={entry}
                  locale={locale}
                  selected={entry.terminal?.address === selectedAddress}
                  onOpen={() =>
                    entry.terminal
                      ? p.onSelectTerminal(entry.terminal.address)
                      : p.onOpenAgent(entry.agent.session_id)
                  }
                />
              ))}
            </ul>
          )}
          {roster.agents !== null && roster.exitedHidden > 0 && !includeAll && (
            <p className="px-1 pt-1 text-micro text-faint-foreground">
              {t(
                `另有 ${roster.exitedHidden} 个已退出的智能体，打开「含已退出」查看`,
                `${roster.exitedHidden} exited agent(s) more: turn on “Include exited” to see them`,
              )}
            </p>
          )}
        </section>

        <h2
          className={cx(
            "mt-3 border-t border-surface-border px-1 pt-3 pb-1 font-semibold tracking-wide",
            CAPS_LABEL,
          )}
        >
          {t("其他终端", "Other terminals")}
          {orderedTerminals.length > 0 && ` (${orderedTerminals.length})`}
        </h2>
        {discovering !== null ? (
          <SkeletonList
            count={4}
            height={64}
            label={t("正在发现终端…", "Discovering terminals…")}
            className="py-1"
          />
        ) : (
          <>
            {terminalsRead.kind === "failed" && (
              <ReadFailure read={terminalsRead} locale={locale} />
            )}
            {rawAgents.length === 0 && terminalsRead.kind !== "read" ? null : visibleAgents.length ===
                0 && rawAgents.length === 0 ? (
              <p className="px-1 text-caption text-faint-foreground">
                {t("这台主机上没有终端", "No terminals on this host")}
              </p>
            ) : visibleAgents.length === 0 ? (
              <EmptyState
                icon={<SquareTerminal size={18} />}
                title={t("未发现匹配的终端", "No matching terminals")}
                hint={
                  isReadOnly
                    ? includeAll
                      ? t(
                          "没有 Spawn 受管终端（只读会话不显示外部终端）。",
                          "No Spawn-managed terminals (read-only sessions never show external ones).",
                        )
                      : t(
                          "没有运行中的 Spawn 受管终端；可打开「含已退出」查看历史。",
                          "No live Spawn-managed terminals; turn on “Include exited” to see past ones.",
                        )
                    : t(
                        "确认 herdr-core 正在运行，或打开「含已退出」。",
                        "Check that herdr-core is running, or turn on “Include exited”.",
                      )
                }
                className="px-3 py-10"
              />
            ) : (
              <ul ref={terminalList} className="space-y-1">
                {orderedTerminals.map((terminal) => {
                  const row = terminalSidebarRow(terminal, locale);
                  const observeOnly = isObserveOnlyTerminal(terminal);
                  const control = terminalControlBadge(terminal, locale);
                  const tel = terminal.telemetry;
                  return (
                    <SidebarItemRow
                      key={terminal.address}
                      selected={terminal.address === selectedAddress}
                      address={terminal.address}
                      standaloneAddress={terminal.address}
                      locale={locale}
                      title={row.tooltip}
                      onClick={() => p.onSelectTerminal(terminal.address)}
                    >
                      <div
                        className={cx(
                          "flex min-w-0 items-center gap-1.5",
                          row.meta.length === 0 && !tel && HOVER_PR,
                        )}
                      >
                        <SquareTerminal
                          size={13}
                          aria-hidden="true"
                          className={cx(
                            "shrink-0",
                            observeOnly ? "text-faint-foreground" : "text-muted-foreground",
                          )}
                        />
                        <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground">
                          {row.title}
                        </span>
                        {terminal.origin.kind === "spawn_managed" && (
                          <Badge tone="purple" className="shrink-0">
                            Spawn
                          </Badge>
                        )}
                        {row.status && (
                          <Badge
                            tone={row.status.tone}
                            dot
                            live={row.status.live}
                            className="shrink-0"
                            title={row.status.detail ?? undefined}
                          >
                            {row.status.label}
                          </Badge>
                        )}
                        {terminal.state.state === "live" &&
                          (observeOnly ? (
                            <span
                              className="shrink-0 text-micro text-faint-foreground"
                              title={control.hint}
                            >
                              {control.label}
                            </span>
                          ) : (
                            <Badge tone={control.tone} className="shrink-0" title={control.hint}>
                              {control.label}
                            </Badge>
                          ))}
                      </div>
                      {row.meta.length > 0 && (
                        <div
                          className={cx(
                            "min-w-0 font-mono text-micro text-faint-foreground",
                            !tel && HOVER_PR,
                          )}
                        >
                          <StartTruncatedPath path={row.meta.join(" · ")} />
                        </div>
                      )}
                      {tel && (
                        <div
                          className={cx(
                            "flex min-w-0 items-center gap-1.5 font-mono text-micro text-faint-foreground",
                            HOVER_PR,
                          )}
                        >
                          <span className="tnum shrink-0">{formatRssKib(tel.total_rss_kib)}</span>
                          {tel.child_count > 0 && (
                            <Badge tone="neutral">+{tel.child_count}</Badge>
                          )}
                          {terminal.session ? (
                            <Badge tone="purple">
                              {terminal.session.format.replace(/_(rollout_)?jsonl$/, "")}
                            </Badge>
                          ) : tel.discovery_status.status === "read_failed" ? (
                            <Badge tone="warning">{t("会话读取失败", "Session unreadable")}</Badge>
                          ) : null}
                          {tel.active_command && (
                            <span className="min-w-0 flex-1 truncate">{tel.active_command}</span>
                          )}
                        </div>
                      )}
                    </SidebarItemRow>
                  );
                })}
              </ul>
            )}
          </>
        )}
      </div>
    </section>
  );
}

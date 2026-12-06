import { Bot, ExternalLink, Search, SquareTerminal } from "lucide-react";

import { terminalMachine } from "../../agentAttach.ts";
import { compareTerminalListOrder, type ReadState, type Roster, type RosterAgent } from "../../agentRoster.ts";
import {
  formatRssKib,
  visibleAgentsForRole,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import { statusSince, statusWords, type StatusTone } from "../../agentStatus.ts";
import { relativeTime } from "../../format.ts";
import { shortAgentId } from "../../home.ts";
import type { Locale } from "../../i18n.ts";
import { hashFor } from "../../navigation.ts";
import type { SessionRole } from "../../token.ts";
import { EmptyState, FOCUS_RING, FOCUS_RING_INSET, chip, cx, tr } from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";
import { Skeleton } from "../ui/skeleton";
import {
  terminalControlBadge,
  terminalStatusPill,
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
  /** Every agent of the log, with this host's terminal of it (agentRoster.ts). */
  roster: Roster;
  /** How this host's terminal discovery stands (agentRoster.ts). */
  terminalsRead: ReadState;
  /** This host's terminals no listed agent owns, as filtered. */
  visibleAgents: readonly DiscoveredTerminal[];
  selectedAddress: string | null;
  includeAll: boolean;
  isReadOnly: boolean;
  onSelectTerminal: (address: string) => void;
  /** Open an agent that has no terminal on this host (its Fleet page). */
  onOpenAgent: (sessionId: string) => void;
}

/** A failed read in plain words: why, and when the list was last read
 * (what is shown is from then), or that it never was. */
function ReadFailure({ read, locale }: { read: Extract<ReadState, { kind: "failed" }>; locale: Locale }) {
  return (
    <p role="alert" className="mb-2 rounded-control bg-fail-tint px-3 py-2 text-caption text-destructive">
      {read.why}
      {" · "}
      {read.lastReadAtMs === null
        ? tr(locale, "还没有读到过", "never read yet")
        : read.shown
          ? tr(
              locale,
              `下面是 ${relativeTime(read.lastReadAtMs, locale)} 读到的`,
              `what is shown was read ${relativeTime(read.lastReadAtMs, locale)}`,
            )
          : tr(
              locale,
              `上次读到是 ${relativeTime(read.lastReadAtMs, locale)}`,
              `last read ${relativeTime(read.lastReadAtMs, locale)}`,
            )}
    </p>
  );
}

const STATUS_TONE: Record<StatusTone, BadgeTone> = {
  success: "success",
  info: "info",
  warning: "warning",
  muted: "neutral",
};

/** The log's agents: each with its one status, as the Fleet page words it.
 * One with a terminal on this host opens that terminal; one without opens
 * its Fleet page. */
function RosterAgents({
  roster,
  locale,
  includeAll,
  selectedAddress,
  onSelectTerminal,
  onOpenAgent,
}: {
  roster: Roster;
  locale: Locale;
  includeAll: boolean;
  selectedAddress: string | null;
  onSelectTerminal: (address: string) => void;
  onOpenAgent: (sessionId: string) => void;
}) {
  const heading = (
    <h2 className="px-1 pb-1 text-micro font-semibold tracking-wide text-faint-foreground uppercase">
      {tr(locale, "智能体", "Agents")}
      {roster.agents !== null && ` (${roster.agents.length})`}
    </h2>
  );
  const failure = roster.agentsRead.kind === "failed" ? roster.agentsRead : null;
  if (roster.agents === null) {
    return (
      <section aria-label={tr(locale, "智能体", "Agents")} className="mb-3">
        {heading}
        {failure !== null ? (
          <ReadFailure read={failure} locale={locale} />
        ) : (
          <div
            aria-busy="true"
            aria-label={tr(locale, "正在读取智能体…", "Reading the agents…")}
            className="space-y-1.5 px-1"
          >
            {Array.from({ length: 3 }).map((_, idx) => (
              <Skeleton key={idx} width="100%" height={54} radius={8} />
            ))}
          </div>
        )}
      </section>
    );
  }
  const hidden =
    roster.exitedHidden > 0 && !includeAll
      ? tr(
          locale,
          `另有 ${roster.exitedHidden} 个已退出的智能体，打开「含已退出」查看`,
          `${roster.exitedHidden} exited agent(s) more: turn on “Include exited” to see them`,
        )
      : null;
  return (
    <section aria-label={tr(locale, "智能体", "Agents")} className="mb-3">
      {heading}
      {failure !== null && <ReadFailure read={failure} locale={locale} />}
      {roster.agents.length === 0 ? (
        <p className="px-1 text-caption text-faint-foreground">
          {tr(locale, "没有匹配的智能体", "No matching agents")}
        </p>
      ) : (
        <ul className="space-y-1">
          {roster.agents.map((entry) => (
            <RosterAgentRow
              key={entry.agent.session_id}
              entry={entry}
              locale={locale}
              selected={entry.terminal !== null && entry.terminal.address === selectedAddress}
              onOpen={() =>
                entry.terminal !== null
                  ? onSelectTerminal(entry.terminal.address)
                  : onOpenAgent(entry.agent.session_id)
              }
            />
          ))}
        </ul>
      )}
      {hidden !== null && <p className="px-1 pt-1 text-micro text-faint-foreground">{hidden}</p>}
    </section>
  );
}

function RosterAgentRow({
  entry,
  locale,
  selected,
  onOpen,
}: {
  entry: RosterAgent;
  locale: Locale;
  selected: boolean;
  onOpen: () => void;
}) {
  const { agent, terminal } = entry;
  const words = statusWords(agent.status, locale);
  const since = statusSince(agent.status);
  const machine = terminal ? terminalMachine(terminal.address) : null;
  const control = terminal ? terminalControlBadge(terminal, locale) : null;
  return (
    <li className="flex items-stretch gap-1">
      <button
        type="button"
        onClick={onOpen}
        aria-current={selected ? "true" : undefined}
        data-agent-row-address={terminal !== null ? terminal.address : undefined}
        className={cx(
          "flex min-h-11 min-w-0 flex-1 flex-col gap-1 rounded-control px-2.5 py-2 text-left transition-colors",
          FOCUS_RING_INSET,
          selected ? "bg-surface-selected shadow-hairline" : "hover:bg-surface-hover",
        )}
      >
        <div className="flex min-w-0 items-center gap-1.5">
          <Bot size={13} aria-hidden="true" className="shrink-0 text-muted-foreground" />
          <span className="truncate font-mono text-label font-semibold text-foreground" title={agent.agent_id}>{shortAgentId(agent.agent_id)}</span>
          {machine && (
            <Badge tone="info" className="shrink-0">
              {machine}
            </Badge>
          )}
          {control && (
            <Badge tone={control.tone} className="shrink-0" title={control.label}>
              {control.label}
            </Badge>
          )}
          <Badge tone={STATUS_TONE[words.tone]} dot className="ml-auto shrink-0" title={agent.session_id}>
            {words.label}
          </Badge>
        </div>
        <div className="line-clamp-2 text-caption text-muted-foreground">{words.reason}</div>
        <div className="flex min-w-0 items-center gap-1.5 text-micro">
          <span className="min-w-0 flex-1 truncate font-medium text-foreground">{words.action}</span>
          {terminal !== null && (
            <span className="shrink-0 truncate font-mono text-faint-foreground">{terminal.address}</span>
          )}
          {since !== null && <span className="tnum shrink-0 text-faint-foreground">{relativeTime(since, locale)}</span>}
        </div>
      </button>
      {terminal !== null && (
        <a
          href={hashFor({ view: "terminal", detail: terminal.address })}
          aria-label={tr(locale, `独立界面打开 ${terminal.address}`, `Open ${terminal.address} standalone`)}
          title={tr(locale, "独立界面打开", "Open standalone terminal")}
          className={cx(
            "inline-flex w-8 shrink-0 items-center justify-center rounded-control text-faint-foreground transition-colors hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING_INSET,
          )}
        >
          <ExternalLink size={12} aria-hidden="true" />
        </a>
      )}
    </li>
  );
}

export function AgentDiscoverySidebar({
  role,
  locale,
  showListOnMobile,
  query,
  onQueryChange,
  originFilter,
  onOriginFilterChange,
  rawAgents,
  roster,
  terminalsRead,
  visibleAgents,
  selectedAddress,
  includeAll,
  isReadOnly,
  onSelectTerminal,
  onOpenAgent,
}: AgentDiscoverySidebarProps) {
  // Controllable live Herdr/PTY carriers first, then controllable exited,
  // then observe-only `proc-*` screens, so the interactive agent terminals
  // are never buried under read-only host processes.
  const orderedTerminals = [...visibleAgents].sort(compareTerminalListOrder);
  return (
    <section
      aria-label={tr(locale, "终端列表", "Terminals")}
      className={cx(
        "min-h-0 flex-col border-surface-border bg-app-shell md:w-72 md:shrink-0 md:border-r lg:w-80",
        showListOnMobile ? "flex flex-1 md:flex-none" : "hidden md:flex",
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
            value={query}
            onChange={(e) => onQueryChange(e.target.value)}
            placeholder={tr(locale, "筛选地址、名称、目录或引擎…", "Filter by address, name, dir or engine…")}
            aria-label={tr(locale, "筛选发现的全局终端", "Filter terminals")}
            className={cx(
              "h-9 w-full rounded-control border border-surface-border bg-surface pr-2.5 pl-8 text-label text-foreground placeholder:text-faint-foreground pointer-coarse:h-11",
              FOCUS_RING_INSET,
            )}
          />
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            onClick={() => onOriginFilterChange("all")}
            className={cx(
              chip(originFilter === "all"),
              "pointer-coarse:h-10",
              FOCUS_RING,
            )}
          >
            {tr(locale, "全部", "All")} ({visibleAgentsForRole(rawAgents, role).length})
          </button>
          <button
            type="button"
            onClick={() => onOriginFilterChange("spawn_managed")}
            className={cx(
              chip(originFilter === "spawn_managed"),
              "pointer-coarse:h-10",
              FOCUS_RING,
            )}
          >
            {tr(locale, "Spawn 受管", "Spawn")}
          </button>
          {role.kind !== "viewer" && (
            <button
              type="button"
              onClick={() => onOriginFilterChange("external")}
              className={cx(
                chip(originFilter === "external"),
                "pointer-coarse:h-10",
                FOCUS_RING,
              )}
            >
              {tr(locale, "外部终端", "External")}
            </button>
          )}
        </div>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-2">
        <RosterAgents
          roster={roster}
          locale={locale}
          includeAll={includeAll}
          selectedAddress={selectedAddress}
          onSelectTerminal={onSelectTerminal}
          onOpenAgent={onOpenAgent}
        />
        <h2 className="px-1 pb-1 text-micro font-semibold tracking-wide text-faint-foreground uppercase">
          {tr(locale, "这台主机的终端", "This host's terminals")}
        </h2>
        {terminalsRead.kind === "reading" && rawAgents.length === 0 ? (
          <div
            aria-busy="true"
            aria-label={tr(locale, "正在发现终端…", "Discovering terminals…")}
            className="space-y-1.5 px-1 py-1"
          >
            {Array.from({ length: 4 }).map((_, idx) => (
              <Skeleton key={idx} width="100%" height={64} radius={8} />
            ))}
          </div>
        ) : (
          <>
            {terminalsRead.kind === "failed" && <ReadFailure read={terminalsRead} locale={locale} />}
            {rawAgents.length === 0 && terminalsRead.kind !== "read" ? null : visibleAgents.length === 0 &&
              rawAgents.length === 0 ? (
              <p className="px-1 text-caption text-faint-foreground">
                {tr(locale, "这台主机上没有终端", "No terminals on this host")}
              </p>
            ) : visibleAgents.length === 0 ? (
              <EmptyState
                icon={<SquareTerminal size={18} />}
                title={tr(locale, "未发现匹配的终端", "No matching terminals")}
                hint={
                  isReadOnly
                    ? includeAll
                      ? tr(locale, "没有 Spawn 受管终端（只读会话不显示外部终端）。", "No Spawn-managed terminals (read-only sessions never show external ones).")
                      : tr(locale, "没有运行中的 Spawn 受管终端；可打开「含已退出」查看历史。", "No live Spawn-managed terminals; turn on “Include exited” to see past ones.")
                    : tr(locale, "确认 herdr-core 正在运行，或打开「含已退出」。", "Check that herdr-core is running, or turn on “Include exited”.")
                }
                className="px-3 py-10"
              />
            ) : (
              <ul className="space-y-1">
                {orderedTerminals.map((terminal) => {
                  const selected = terminal.address === selectedAddress;
                  const status = terminalStatusPill(terminal, locale);
                  const machine = terminalMachine(terminal.address);
                  const control = terminalControlBadge(terminal, locale);
                  return (
                    <li key={terminal.address} className="flex items-stretch gap-1">
                      <button
                        type="button"
                        onClick={() => onSelectTerminal(terminal.address)}
                        aria-current={selected ? "true" : undefined}
                        data-agent-row-address={terminal.address}
                        className={cx(
                          "flex min-h-11 min-w-0 flex-1 flex-col gap-1 rounded-control px-2.5 py-2 text-left transition-colors",
                          FOCUS_RING_INSET,
                          selected
                            ? "bg-surface-selected shadow-hairline"
                            : "hover:bg-surface-hover",
                        )}
                      >
                        <div className="flex min-w-0 items-center gap-1.5">
                          <span className="truncate font-mono text-label font-semibold text-foreground">
                            {terminal.address}
                          </span>
                          {machine && <Badge tone="info">{machine}</Badge>}
                          {terminal.origin.kind === "spawn_managed" ? (
                            <Badge tone="purple">Spawn</Badge>
                          ) : (
                            <Badge tone="neutral">{tr(locale, "外部", "External")}</Badge>
                          )}
                          <Badge
                            tone={control.tone}
                            title={control.hint}
                          >
                            {control.label}
                          </Badge>
                          <Badge
                            tone={status.tone}
                            dot
                            live={status.live}
                            className="ml-auto shrink-0"
                            title={status.detail ?? undefined}
                          >
                            {status.label}
                          </Badge>
                        </div>
                        <div className="flex min-w-0 items-center gap-1.5 text-caption text-muted-foreground">
                          <span className="min-w-0 flex-1 truncate">
                            {terminal.name ??
                              (terminal.title || terminal.argv[0] || "terminal")}
                          </span>
                          <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                            {terminal.cols}×{terminal.rows} · T{terminal.turn}
                          </span>
                        </div>
                        <div className="flex min-w-0 items-center gap-1.5 text-micro text-faint-foreground">
                          {terminal.agent && (
                            <span className="shrink-0 font-mono text-muted-foreground" title={terminal.agent}>
                              {shortAgentId(terminal.agent)}
                            </span>
                          )}
                          <span className="min-w-0 flex-1 truncate font-mono">
                            {terminal.cwd}
                          </span>
                        </div>
                        {terminal.telemetry && (
                          <div className="flex min-w-0 items-center gap-1.5 font-mono text-micro text-faint-foreground">
                            <span className="tnum shrink-0">
                              {formatRssKib(terminal.telemetry.total_rss_kib)}
                            </span>
                            {terminal.telemetry.child_count > 0 && (
                              <Badge tone="neutral">
                                +{terminal.telemetry.child_count}
                              </Badge>
                            )}
                            {terminal.session ? (
                              <Badge tone="purple">
                                {terminal.session.format.replace(
                                  /_(rollout_)?jsonl$/,
                                  "",
                                )}
                              </Badge>
                            ) : terminal.telemetry.discovery_status.status ===
                              "read_failed" ? (
                              <Badge tone="warning">
                                {tr(locale, "会话读取失败", "Session unreadable")}
                              </Badge>
                            ) : null}
                            {terminal.telemetry.active_command && (
                              <span className="min-w-0 flex-1 truncate">
                                {terminal.telemetry.active_command}
                              </span>
                            )}
                          </div>
                        )}
                      </button>
                      <a
                        href={hashFor({ view: "terminal", detail: terminal.address })}
                        aria-label={tr(locale, `独立界面打开 ${terminal.address}`, `Open ${terminal.address} standalone`)}
                        title={tr(locale, "独立界面打开", "Open standalone terminal")}
                        className={cx(
                          "inline-flex w-8 shrink-0 items-center justify-center rounded-control text-faint-foreground transition-colors hover:bg-surface-hover hover:text-foreground",
                          FOCUS_RING_INSET,
                        )}
                      >
                        <ExternalLink size={12} aria-hidden="true" />
                      </a>
                    </li>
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

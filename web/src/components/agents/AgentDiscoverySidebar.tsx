import { Bot, ExternalLink, Search, SquareTerminal } from "lucide-react";
import { useRef } from "react";

import { terminalMachine } from "../../agentAttach.ts";
import { compareTerminalListOrder, type ReadState, type Roster, type RosterAgent } from "../../agentRoster.ts";
import {
  formatRssKib,
  visibleAgentsForRole,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import { statusSince, statusWords, type StatusTone } from "../../agentStatus.ts";
import { relativeTime } from "../../format.ts";
import { useDelayedStatus } from "../../delayedStatus.ts";
import { useShiftGuard } from "../../shiftGuard.ts";
import { currentToolText, shortAgentId } from "../../home.ts";
import type { Locale } from "../../i18n.ts";
import { hashFor } from "../../navigation.ts";
import type { SessionRole } from "../../token.ts";
import { EmptyState, FOCUS_RING, FOCUS_RING_INSET, StartTruncatedPath, chip, cx, tr } from "../ui";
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

function StandaloneLink({ address, locale }: { address: string; locale: Locale }) {
  return (
    <a
      href={hashFor({ view: "terminal", detail: address })}
      aria-label={tr(locale, `独立界面打开 ${address}`, `Open ${address} standalone`)}
      title={tr(locale, "独立界面打开", "Open standalone terminal")}
      className={cx(
        "absolute right-1.5 bottom-1.5 inline-flex size-6 items-center justify-center rounded-control text-faint-foreground opacity-0 transition-opacity hover:bg-surface-hover hover:text-foreground group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100 pointer-coarse:opacity-75",
        FOCUS_RING_INSET,
      )}
    >
      <ExternalLink size={12} aria-hidden="true" />
    </a>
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
  const machine = terminal ? (terminal.machine?.trim() || terminalMachine(terminal.address)) : null;
  const shortAddr = terminal ? stripTerminalMachine(terminal.address, machine) : null;
  const addrText = terminal ? (machine ? `${machine} · ${shortAddr}` : terminal.address) : null;
  const observeOnly = terminal !== null && isObserveOnlyTerminal(terminal);
  const control = observeOnly ? terminalControlBadge(terminal, locale) : null;
  const kind = agent.status?.kind ?? null;
  // #748: remote rows carry an explicit resident/ephemeral tag. Local rows
  // already say it through the shortened `agent_resident_*`/`agent_worker_*`
  // id, so they keep their compact line.
  const remote = agent.remote;
  const residentName =
    remote?.resident_name || /^agent_resident_(.+)$/.exec(agent.agent_id)?.[1] || null;
  const roleTag = remote
    ? residentName
      ? tr(locale, `常驻 · ${residentName}`, `resident · ${residentName}`)
      : tr(locale, "临时工作线程", "ephemeral worker")
    : null;
  const remoteNode = remote
    ? [remote.node, [remote.engine, remote.model].filter(Boolean).join("/")]
        .filter((part): part is string => Boolean(part))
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
    remote?.job_id ? `${tr(locale, "远端作业", "remote job")} ${remote.job_id}` : null,
    words.action,
    terminal ? `${terminal.address} · ${terminalControlBadge(terminal, locale).hint}` : null,
  ]
    .filter((part): part is string => Boolean(part))
    .join(" · ");

  return (
    <li className="group relative">
      <button
        type="button"
        onClick={onOpen}
        aria-current={selected ? "true" : undefined}
        data-agent-row-address={terminal !== null ? terminal.address : undefined}
        title={tooltip}
        className={cx(
          "flex min-h-11 w-full min-w-0 flex-col gap-0.5 rounded-control px-2.5 py-2 text-left transition-colors",
          FOCUS_RING_INSET,
          selected ? "bg-surface-selected shadow-hairline" : "hover:bg-surface-hover",
        )}
      >
        <div
          className={cx(
            "flex min-w-0 items-center gap-1.5",
            terminal !== null && !needsFooter && detailText === null && "group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7",
          )}
        >
          <Bot size={13} aria-hidden="true" className="shrink-0 text-muted-foreground" />
          <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground" title={agent.agent_id}>
            {shortAgentId(agent.agent_id)}
          </span>
          {roleTag && (
            <span className="shrink-0 rounded px-1 py-px text-micro text-faint-foreground ring-1 ring-inset ring-surface-border" title={roleTag}>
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
              terminal !== null && !needsFooter && "group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7",
            )}
          >
            {detailText}
          </div>
        )}
        {needsFooter && (
          <div
            className={cx(
              "flex min-w-0 items-center gap-1.5 text-micro",
              terminal !== null && "group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7",
            )}
          >
            {footerLeft !== null ? (
              <span className="min-w-0 flex-1 truncate font-mono text-faint-foreground">{footerLeft}</span>
            ) : kind === "needs_owner" ? (
              <span className="min-w-0 flex-1 truncate font-medium text-warning">{words.action}</span>
            ) : (
              <span className="min-w-0 flex-1" />
            )}
            {since !== null && <span className="tnum shrink-0 text-faint-foreground">{relativeTime(since, locale)}</span>}
          </div>
        )}
      </button>
      {terminal !== null && <StandaloneLink address={terminal.address} locale={locale} />}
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
  const terminalList = useRef<HTMLUListElement>(null);
  useShiftGuard(terminalList, orderedTerminals.map((terminal) => terminal.address).join("\n"));
  // A discovery that answers within 400 ms never flashes the skeleton; once shown it holds 400 ms.
  const discovering = useDelayedStatus("terminals", terminalsRead.kind === "reading" && rawAgents.length === 0 ? true : null);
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
        <h2 className="mt-3 border-t border-surface-border px-1 pt-3 pb-1 text-micro font-semibold tracking-wide text-faint-foreground uppercase">
          {tr(locale, "其他终端", "Other terminals")}
          {orderedTerminals.length > 0 && ` (${orderedTerminals.length})`}
        </h2>
          {discovering !== null ? (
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
                <ul ref={terminalList} className="space-y-1">
                  {orderedTerminals.map((terminal) => {
                    const selected = terminal.address === selectedAddress;
                    const row = terminalSidebarRow(terminal, locale);
                    const observeOnly = isObserveOnlyTerminal(terminal);
                    const control = terminalControlBadge(terminal, locale);
                    return (
                      <li key={terminal.address} className="group relative">
                        <button
                          type="button"
                          onClick={() => onSelectTerminal(terminal.address)}
                          aria-current={selected ? "true" : undefined}
                          data-agent-row-address={terminal.address}
                          title={row.tooltip}
                          className={cx(
                            "flex min-h-11 w-full min-w-0 flex-col gap-0.5 rounded-control px-2.5 py-2 text-left transition-colors",
                            FOCUS_RING_INSET,
                            selected
                              ? "bg-surface-selected shadow-hairline"
                              : "hover:bg-surface-hover",
                          )}
                        >
                          <div
                            className={cx(
                              "flex min-w-0 items-center gap-1.5",
                              row.meta.length === 0 &&
                                !terminal.telemetry &&
                                "group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7",
                            )}
                          >
                            <SquareTerminal
                              size={13}
                              aria-hidden="true"
                              className={cx("shrink-0", observeOnly ? "text-faint-foreground" : "text-muted-foreground")}
                            />
                            <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground">
                              {row.title}
                            </span>
                            {terminal.origin.kind === "spawn_managed" && (
                              <Badge tone="purple" className="shrink-0">Spawn</Badge>
                            )}
                            {row.status !== null && (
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
                                <span className="shrink-0 text-micro text-faint-foreground" title={control.hint}>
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
                                !terminal.telemetry && "group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7",
                              )}
                            >
                              {/* The cwd comes last: keep its tail in view. */}
                              <StartTruncatedPath path={row.meta.join(" · ")} />
                            </div>
                          )}
                          {terminal.telemetry && (
                            <div className="flex min-w-0 items-center gap-1.5 font-mono text-micro text-faint-foreground group-hover:pr-6 group-focus-within:pr-6 pointer-coarse:pr-7">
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
                        <StandaloneLink address={terminal.address} locale={locale} />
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

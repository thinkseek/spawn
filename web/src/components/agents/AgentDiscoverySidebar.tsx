import { Search, SquareTerminal } from "lucide-react";

import {
  formatRssKib,
  visibleAgentsForRole,
  type AgentDiscoveryState,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import type { Locale } from "../../i18n.ts";
import type { SessionRole } from "../../token.ts";
import { EmptyState, FOCUS_RING, FOCUS_RING_INSET, chip, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import {
  agentStatusBadge,
  liveStateLabel,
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
  visibleAgents: readonly DiscoveredTerminal[];
  discovery: AgentDiscoveryState;
  selectedAddress: string | null;
  includeAll: boolean;
  isReadOnly: boolean;
  onSelectTerminal: (address: string) => void;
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
  visibleAgents,
  discovery,
  selectedAddress,
  includeAll,
  isReadOnly,
  onSelectTerminal,
}: AgentDiscoverySidebarProps) {
  return (
    <section
      aria-label="Global Herdr terminals"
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
            placeholder="筛选地址、名称、工作目录或引擎…"
            aria-label="筛选发现的全局终端"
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
            全部 ({visibleAgentsForRole(rawAgents, role).length})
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
            Spawn 受管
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
              外部终端
            </button>
          )}
        </div>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-2">
        {discovery.kind === "loading" && rawAgents.length === 0 ? (
          <div className="grid h-40 place-items-center text-caption text-faint-foreground">
            正在发现全局 Herdr 终端…
          </div>
        ) : discovery.kind === "unauthorized" ? (
          <div className="rounded-control bg-fail-tint p-3 text-caption text-destructive">
            {discovery.message}
          </div>
        ) : discovery.kind === "forbidden" ? (
          <div className="rounded-control bg-fail-tint p-3 text-caption text-destructive">
            {discovery.message}
          </div>
        ) : (
          <>
            {discovery.kind === "error" && (
              <div className="mb-2 rounded-control bg-fail-tint px-3 py-2 text-caption text-destructive">
                {discovery.message}
              </div>
            )}
            {visibleAgents.length === 0 ? (
              <EmptyState
                icon={<SquareTerminal size={18} />}
                title="未发现匹配的终端"
                hint={
                  isReadOnly
                    ? includeAll
                      ? "当前无运行中或已退出的 Spawn 受管 Herdr 终端（ReadOnlyViewer 不会显示外部非受管终端）。"
                      : "当前无运行中的 Spawn 受管 Herdr 终端；可切换「包含已退出 (?all=true)」查看历史 Spawn 终端（外部终端仍不曝光）。"
                    : "确认 herdr-core 正在运行，或切换「仅运行中 / 包含已退出 (?all=true)」查看更多终端。"
                }
                className="px-3 py-10"
              />
            ) : (
              <ul className="space-y-1">
                {visibleAgents.map((terminal) => {
                  const selected = terminal.address === selectedAddress;
                  const stBadge = agentStatusBadge(terminal.agent_status);
                  const liveMeta = liveStateLabel(terminal.state);
                  return (
                    <li key={terminal.address}>
                      <button
                        type="button"
                        onClick={() => onSelectTerminal(terminal.address)}
                        aria-current={selected ? "true" : undefined}
                        className={cx(
                          "flex min-h-11 w-full flex-col gap-1 rounded-control px-2.5 py-2 text-left transition-colors",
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
                          {terminal.origin.kind === "spawn_managed" ? (
                            <Badge tone="purple">Spawn</Badge>
                          ) : (
                            <Badge tone="neutral">External</Badge>
                          )}
                          <Badge
                            tone={stBadge.tone}
                            dot
                            live={terminal.agent_status === "working"}
                            className="ml-auto"
                          >
                            {stBadge.label}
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
                          <Badge tone={liveMeta.tone}>{liveMeta.label}</Badge>
                          {terminal.agent && (
                            <span className="shrink-0 font-mono text-muted-foreground">
                              {terminal.agent}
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
                                {tr(locale, "会话读取失败", "read_failed")}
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

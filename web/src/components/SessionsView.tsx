import { PanelRight, PanelRightClose } from "lucide-react";
import { useCallback } from "react";

import type { Freshness, Observation, OverviewSession, RsiSummary } from "../api";
import type { SessionTail } from "../api";
import { inputTarget } from "../commands";
import { relativeTime } from "../format";
import { DetailsRail, ExecutionSummary, RailContent } from "./DetailsRail";
import { SessionPicker } from "./SessionPicker";
import { Timeline } from "./Timeline";
import { Button, Drawer, EmptyState, LiveStatus, PageHeader, tr, useLocale } from "./ui";

export interface SessionsViewProps {
  sessions: OverviewSession[];
  detail: SessionTail | null;
  sessionError: string | null;
  freshness: Freshness | null;
  error: string | null;
  agentId: string | null;
  sessionId: string | null;
  sessionName: string | null;
  rsi: RsiSummary | null;
  observation: Observation | null;
  selectedId: string | null;
  pollNames: Map<string, string>;
  /** The details panel: a folding rail on wide screens, a drawer on
   * narrow ones; one header button opens and closes both. */
  railOpen: boolean;
  onSelectSession: (sessionId: string) => void;
  onSetRailOpen: (open: boolean) => void;
}

/** Lazy-loaded Session timeline & trace inspection workspace (`#/sessions`). */
export function SessionsView({
  sessions,
  detail,
  sessionError,
  freshness,
  error,
  agentId,
  sessionId,
  sessionName,
  rsi,
  observation,
  selectedId,
  pollNames,
  railOpen,
  onSelectSession,
  onSetRailOpen,
}: SessionsViewProps) {
  const { locale } = useLocale();
  const nameOf = useCallback((id: string) => pollNames.get(id) ?? null, [pollNames]);
  // A span detail opening folds the rail away: one side panel at a time.
  const closeRail = useCallback(() => onSetRailOpen(false), [onSetRailOpen]);
  const detailsLabel = tr(locale, "详情", "Details");

  return (
    <div className="flex min-h-0 min-w-0 flex-1">
      <main className="flex min-w-0 flex-1 flex-col bg-page-canvas">
        <PageHeader
          title={
            <>
              <SessionPicker
                sessions={sessions}
                selectedId={selectedId}
                title={sessionName ?? agentId ?? sessionId ?? tr(locale, "选择会话", "Choose a session")}
                nameOf={nameOf}
                onSelect={onSelectSession}
              />
              {sessionId && (sessionName || agentId) && (
                <span
                  className="hidden max-w-[16rem] truncate rounded bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground select-all xl:inline"
                  title={sessionId}
                >
                  {sessionId}
                </span>
              )}
            </>
          }
        >
          {freshness && (
            <span className="tnum hidden text-caption text-muted-foreground lg:inline">
              {tr(locale, `${freshness.event_count} 条事件`, `${freshness.event_count} events`)}
              <span className="mx-1.5 text-faint-foreground">·</span>
              {relativeTime(freshness.last_event_at_ms, locale)}
            </span>
          )}
          <ExecutionSummary detail={detail} className="hidden md:inline-flex" />
          <LiveStatus error={error} label="" />
          {selectedId && (
            <Button
              onClick={() => onSetRailOpen(!railOpen)}
              title={railOpen ? tr(locale, "收起详情", "Hide details") : tr(locale, "会话详情", "Session details")}
              className={railOpen ? "text-foreground" : undefined}
            >
              {railOpen ? <PanelRightClose size={13} /> : <PanelRight size={13} />}
              <span>{detailsLabel}</span>
            </Button>
          )}
        </PageHeader>

        {!selectedId ? (
          <div className="grid min-h-0 flex-1 place-items-center px-6">
            <EmptyState
              title={tr(locale, "暂无会话", "No sessions yet")}
              hint={tr(locale, "Agent 开始工作后会出现在这里", "Sessions appear here once an agent starts")}
            />
          </div>
        ) : detail ? (
          <Timeline
            key={selectedId}
            sessionId={detail.session_id}
            tail={detail.window}
            executions={detail.executions}
            to={inputTarget(detail.session_id, pollNames.get(detail.session_id) ?? null, detail.agent_id)}
            reassignedTo={detail.reassigned_to}
            reassignedFrom={detail.reassigned_from}
            onOpenSession={onSelectSession}
            sidePanelOpen={railOpen}
            onSpanOpen={closeRail}
          />
        ) : (
          <div className="grid min-h-0 flex-1 place-items-center px-6">
            <p className="text-caption text-faint-foreground">
              {sessionError
                ? tr(locale, "无法加载该会话", "Could not load this session")
                : tr(locale, "正在加载会话…", "Loading session…")}
            </p>
          </div>
        )}
      </main>

      {railOpen && selectedId && (
        <>
          <DetailsRail className="hidden lg:flex" rsi={rsi} detail={detail} observation={observation} />
          {/* Narrow screens: the same cards in a drawer, with the execution
              the header has no room for. */}
          <div className="lg:hidden">
            <Drawer
              width="max-w-sm"
              onClose={closeRail}
              header={
                <h2 className="min-w-0 truncate text-title-sm font-semibold text-foreground">
                  {tr(locale, "会话详情", "Session details")}
                </h2>
              }
            >
              <div className="min-h-0 flex-1 space-y-3 overflow-y-auto bg-app-shell p-3">
                <RailContent rsi={rsi} detail={detail} observation={observation} withExecution />
              </div>
            </Drawer>
          </div>
        </>
      )}
    </div>
  );
}

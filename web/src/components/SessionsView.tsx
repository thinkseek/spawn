import { Archive, PanelRight, PanelRightClose } from "lucide-react";
import { Suspense, useCallback, useEffect, useState } from "react";

import type { Freshness, Observation, OverviewSession, RsiSummary, SessionTail } from "../api";
import { inputTarget } from "../commands";
import { relativeTime } from "../format";
import { DetailsRail, ExecutionSummary, RailContent } from "./DetailsRail";
import { retryableLazy } from "./RouteErrorBoundary";
import { SessionPicker } from "./SessionPicker";
import { Timeline } from "./Timeline";
import { Button, Drawer, EmptyState, FOCUS_RING, LiveStatus, PageHeader, cx, useLocale } from "./ui";

const RawArchiveView = retryableLazy(() =>
  import("./RawArchiveView").then((m) => ({ default: m.RawArchiveView })),
);

const isArchiveHash = () =>
  typeof window !== "undefined" && new URLSearchParams(window.location.hash.split("?")[1] ?? "").get("tab") === "archive";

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
  railOpen: boolean;
  readOnly?: boolean;
  onSelectSession: (sessionId: string) => void;
  onSetRailOpen: (open: boolean) => void;
}

export function SessionsView(p: SessionsViewProps) {
  const { sessions, detail, sessionError, freshness, error, agentId, sessionId, sessionName } = p;
  const { rsi, observation, selectedId, pollNames, railOpen, readOnly = true, onSelectSession, onSetRailOpen } = p;
  const { locale, t } = useLocale();
  const [archiveMode, setArchiveMode] = useState(isArchiveHash);
  useEffect(() => {
    const sync = () => setArchiveMode(isArchiveHash());
    window.addEventListener("hashchange", sync);
    return () => window.removeEventListener("hashchange", sync);
  }, []);
  const setMode = useCallback((archive: boolean) => {
    setArchiveMode(archive);
    if (typeof window === "undefined") return;
    const [base = "#/sessions", rawQs = ""] = window.location.hash.split("?");
    const params = new URLSearchParams(rawQs);
    if (archive) params.set("tab", "archive");
    else params.delete("tab");
    const qs = params.toString();
    const next = qs ? `${base}?${qs}` : base;
    if (window.location.hash !== next) window.history.replaceState(null, "", next);
  }, []);
  const nameOf = useCallback((id: string) => pollNames.get(id) ?? null, [pollNames]);
  const closeRail = useCallback(() => onSetRailOpen(false), [onSetRailOpen]);

  return (
    <div className="flex min-h-0 min-w-0 flex-1">
      <main className="flex min-w-0 flex-1 flex-col bg-page-canvas">
        <PageHeader
          title={
            <>
              <div className="inline-flex items-center rounded-control border border-surface-border bg-inset p-0.5 text-micro">
                <button
                  type="button"
                  aria-pressed={!archiveMode}
                  onClick={() => setMode(false)}
                  className={cx(
                    "rounded-chip px-2 py-1 font-medium transition-colors pointer-coarse:min-h-11 pointer-coarse:px-2.5",
                    !archiveMode ? "bg-surface text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {t("实时调用链", "Live traces")}
                </button>
                <button
                  type="button"
                  aria-pressed={archiveMode}
                  onClick={() => setMode(true)}
                  className={cx(
                    "inline-flex items-center gap-1 rounded-chip px-2 py-1 font-medium transition-colors pointer-coarse:min-h-11 pointer-coarse:px-2.5",
                    archiveMode ? "bg-surface text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  <Archive size={12} aria-hidden="true" />
                  <span>{t("原始归档", "Raw archive")}</span>
                </button>
              </div>
              {!archiveMode && (
                <div className="min-w-0 pointer-coarse:[&_h1>button]:min-h-11 pointer-coarse:[&_h1>button]:min-w-11 pointer-coarse:[&_h1>button]:h-auto">
                  <SessionPicker
                    sessions={sessions}
                    selectedId={selectedId}
                    title={sessionName ?? agentId ?? sessionId ?? t("选择会话", "Choose a session")}
                    nameOf={nameOf}
                    onSelect={onSelectSession}
                  />
                </div>
              )}
              {!archiveMode && sessionId && (sessionName || agentId) && (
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
          {!archiveMode && freshness && (
            <span className="tnum hidden text-caption text-muted-foreground lg:inline">
              {t(`${freshness.event_count} 条事件`, `${freshness.event_count} events`)}
              <span className="mx-1.5 text-faint-foreground">·</span>
              {relativeTime(freshness.last_event_at_ms, locale)}
            </span>
          )}
          {!archiveMode && <ExecutionSummary detail={detail} className="hidden md:inline-flex" />}
          <LiveStatus error={error} label={t("实时", "Live")} />
          {!archiveMode && selectedId && (
            <Button
              onClick={() => onSetRailOpen(!railOpen)}
              title={railOpen ? t("收起详情", "Hide details") : t("会话详情", "Session details")}
              className={railOpen ? "text-foreground" : undefined}
            >
              {railOpen ? <PanelRightClose size={13} /> : <PanelRight size={13} />}
              <span>{t("详情", "Details")}</span>
            </Button>
          )}
        </PageHeader>

        {archiveMode ? (
          <Suspense fallback={<p className="p-6 text-caption text-faint-foreground">{t("正在加载原始归档…", "Loading raw archive…")}</p>}>
            <RawArchiveView />
          </Suspense>
        ) : !selectedId ? (
          <div className="grid min-h-0 flex-1 place-items-center px-6">
            <EmptyState
              title={t("暂无会话", "No sessions yet")}
              hint={t("Agent 开始工作后会出现在这里", "Sessions appear here once an agent starts")}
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
            readOnly={readOnly}
            onOpenSession={onSelectSession}
            sidePanelOpen={railOpen}
            onSpanOpen={closeRail}
          />
        ) : (
          <div className="grid min-h-0 flex-1 place-items-center px-6">
            <p className="text-caption text-faint-foreground">
              {sessionError ? t("无法加载该会话", "Could not load this session") : t("正在加载会话…", "Loading session…")}
            </p>
          </div>
        )}
      </main>

      {!archiveMode && railOpen && selectedId && (
        <>
          <DetailsRail className="hidden lg:flex" rsi={rsi} detail={detail} observation={observation} />
          <div className="lg:hidden">
            <Drawer
              width="max-w-sm"
              onClose={closeRail}
              header={
                <h2 className="min-w-0 truncate text-title-sm font-semibold text-foreground" title={t("会话详情", "Session details")}>
                  {t("会话详情", "Session details")}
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

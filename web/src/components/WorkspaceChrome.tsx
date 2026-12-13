import { ArrowLeft, CheckCircle2, Lock, MessageSquarePlus, SendHorizontal, ShieldCheck } from "lucide-react";
import { useEffect, useMemo, useState, type ReactNode } from "react";

import { postMaster } from "../api";
import type { GradingCatalog } from "../grading";
import { fetchGrading, peekGrading } from "../gradingApi";
import { newKey, textProblem } from "../input";
import { MASTER_MODES, masterBody, masterVerdict, modeText, type MasterMode } from "../master";
import type { Mission } from "../missions";
import { handleHashLinkClick, withRouteContext, type RouteContext } from "../navigation";
import { missionName } from "../ordering";
import {
  acceptPolicyLabel,
  canDispatchNewChat,
  composeNewChatDispatch,
  deriveProjectPolicy,
} from "../projectPolicy";
import type { SessionRole } from "../token";
import { Drawer, FOCUS_RING, cx, tr, useLocale } from "./ui";

export interface SubnavTab {
  id: string;
  label: string;
  href: string;
  active: boolean;
  onSelect: () => void;
}

/** Compact contextual sub-navigation strip shared by Projects, Chat, and
 * Settings. Wraps cleanly on narrow viewports with zero horizontal overflow. */
export function WorkspaceSubnav({
  label,
  tabs,
  trailing,
}: {
  label: string;
  tabs: readonly SubnavTab[];
  trailing?: ReactNode;
}) {
  return (
    <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-4 py-2 sm:px-5">
      <nav aria-label={label} className="flex min-w-0 flex-wrap items-center gap-1">
        {tabs.map((tab) => (
          <a
            key={tab.id}
            href={tab.href}
            aria-current={tab.active ? "page" : undefined}
            onClick={(event) => handleHashLinkClick(event, tab.href, () => tab.onSelect())}
            className={cx(
              "inline-flex h-8 items-center rounded-control px-2.5 text-caption font-medium transition-colors pointer-coarse:h-10",
              tab.active
                ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            {tab.label}
          </a>
        ))}
      </nav>
      {trailing && <div className="ml-auto flex min-w-0 flex-wrap items-center gap-1.5">{trailing}</div>}
    </div>
  );
}

/** Return-path breadcrumb shown when a user jumps from a project/task into
 * Chat, Session Trace, Grading, or Cost so context and back navigation stay
 * one click/tap away alongside browser Back. */
export function ProjectContextBar({
  context,
  missions,
  onNavigateHash,
}: {
  context: RouteContext;
  missions: readonly Mission[];
  onNavigateHash: (hash: string) => void;
}) {
  const { locale } = useLocale();
  if (context.missionId === null && context.from === null) return null;
  const mission =
    context.missionId !== null
      ? (missions.find((entry) => entry.id === context.missionId) ?? null)
      : null;
  const projectLabel = mission
    ? missionName(mission)
    : context.missionId !== null
      ? tr(locale, `项目 #${context.missionId}`, `Project #${context.missionId}`)
      : null;
  const backHash =
    context.from ??
    (context.missionId !== null
      ? withRouteContext("#/missions", { missionId: context.missionId, taskId: context.taskId })
      : "#/missions");

  return (
    <div
      data-testid="project-context-bar"
      className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-inset px-4 py-1.5 text-caption sm:px-5"
    >
      <a
        href={backHash}
        onClick={(event) => handleHashLinkClick(event, backHash, onNavigateHash)}
        className={cx(
          "inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 font-medium text-foreground hover:bg-surface-hover pointer-coarse:min-h-8",
          FOCUS_RING,
        )}
      >
        <ArrowLeft size={13} aria-hidden="true" />
        <span>
          {projectLabel
            ? tr(locale, `返回项目：${projectLabel}`, `Back to project: ${projectLabel}`)
            : tr(locale, "返回上一页", "Back")}
        </span>
      </a>
      {context.taskId !== null && (
        <span className="tnum rounded-chip bg-surface px-2 py-0.5 text-micro text-muted-foreground shadow-hairline">
          {tr(locale, `关联任务`, `Linked task`)}
        </span>
      )}
    </div>
  );
}

/** New Chat drawer: shows the read-only inherited project policy (loading the
 * real `/api/grading` catalog so routable presets display reliably) and
 * dispatches strictly through real `POST /api/master/message` parameters
 * (`context`, `mode`, `text`). */
export function NewChatDialog({
  missions,
  initialMissionId,
  catalog,
  role,
  onClose,
  onDispatched,
}: {
  missions: readonly Mission[];
  initialMissionId: number | null;
  catalog?: GradingCatalog | null;
  role: SessionRole;
  onClose: () => void;
  onDispatched?: (missionId: number | null) => void;
}) {
  const { locale } = useLocale();
  const [loadedCatalog, setLoadedCatalog] = useState<GradingCatalog | null>(() =>
    catalog !== undefined ? catalog : peekGrading(),
  );
  useEffect(() => {
    if (catalog !== undefined) {
      setLoadedCatalog(catalog);
      return;
    }
    const controller = new AbortController();
    void fetchGrading(controller.signal).then(
      (next) => setLoadedCatalog(next),
      () => undefined,
    );
    return () => controller.abort();
  }, [catalog]);

  const selectable = useMemo(
    () => missions.filter((entry): entry is Mission & { id: number } => entry.id !== null),
    [missions],
  );
  const [selectedMissionId, setSelectedMissionId] = useState<number | null>(
    () => initialMissionId ?? selectable[0]?.id ?? null,
  );
  const activeMission = useMemo(
    () => selectable.find((entry) => entry.id === selectedMissionId) ?? null,
    [selectable, selectedMissionId],
  );
  const inherited = useMemo(
    () => deriveProjectPolicy(activeMission, loadedCatalog),
    [activeMission, loadedCatalog],
  );
  const canSubmit = canDispatchNewChat(role);
  const [deliveryMode, setDeliveryMode] = useState<MasterMode>("auto");
  const [prompt, setPrompt] = useState("");
  const [busy, setBusy] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [delivered, setDelivered] = useState<{ woke: boolean } | null>(null);

  const submit = async () => {
    if (!canSubmit || busy) return;
    const problem = textProblem(prompt);
    if (problem) {
      setSubmitError(problem);
      return;
    }
    setBusy(true);
    setSubmitError(null);
    const payload = composeNewChatDispatch(prompt, inherited, deliveryMode);
    const key = newKey();
    try {
      const reply = await postMaster(
        masterBody(payload.text, payload.mode, key, payload.context),
      );
      const verdict = masterVerdict(reply.status, reply.body);
      if (verdict.state === "sent") {
        setDelivered({ woke: verdict.woke });
        setPrompt("");
        onDispatched?.(selectedMissionId);
      } else {
        setSubmitError(verdict.error);
      }
    } catch (cause) {
      setSubmitError(
        cause instanceof Error
          ? cause.message
          : tr(locale, "发送失败，请稍后重试。", "Send failed; please retry."),
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <Drawer
      onClose={onClose}
      width="max-w-xl"
      header={
        <div className="flex min-w-0 flex-1 items-center gap-2">
          <MessageSquarePlus size={16} className="shrink-0 text-foreground" aria-hidden="true" />
          <h2 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "新建项目对话", "New project chat")}
          </h2>
        </div>
      }
    >
      <div className="min-h-0 flex-1 space-y-4 overflow-y-auto px-4 py-4 sm:px-5">
        <div className="space-y-1.5">
          <label htmlFor="new-chat-project" className="block text-caption font-medium text-foreground">
            {tr(locale, "所属项目", "Project")}
          </label>
          <select
            id="new-chat-project"
            value={selectedMissionId ?? ""}
            onChange={(event) => {
              const raw = event.target.value;
              setSelectedMissionId(raw ? Number(raw) : null);
              setDelivered(null);
            }}
            className={cx(
              "h-9 w-full rounded-control border border-surface-border bg-surface px-3 text-label text-foreground pointer-coarse:h-11",
              FOCUS_RING,
            )}
          >
            <option value="">{tr(locale, "未绑定项目（使用全局默认策略）", "No project (global defaults)")}</option>
            {selectable.map((mission) => (
              <option key={mission.id} value={mission.id}>
                {missionName(mission)}
              </option>
            ))}
          </select>
        </div>

        <section
          aria-label={tr(locale, "继承的项目策略", "Inherited project policy")}
          data-testid="inherited-policy-card"
          className="space-y-2 rounded-card border border-surface-border bg-inset p-3.5 text-caption"
        >
          <div className="flex items-center justify-between gap-2">
            <span className="inline-flex items-center gap-1.5 font-semibold text-foreground">
              <ShieldCheck size={14} className="shrink-0 text-success" aria-hidden="true" />
              {inherited.projectName
                ? tr(locale, `已默认继承「${inherited.projectName}」策略`, `Inherits policy from "${inherited.projectName}"`)
                : tr(locale, "使用全局默认策略", "Using global default policy")}
            </span>
          </div>
          <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1">
            <dt className="text-faint-foreground">{tr(locale, "验收策略", "Acceptance")}</dt>
            <dd className="text-foreground">{acceptPolicyLabel(inherited.acceptMode, locale)}</dd>
            <dt className="text-faint-foreground">{tr(locale, "预算上限", "Budget ceiling")}</dt>
            <dd className="tnum text-foreground">
              {inherited.budgetMinutes !== null
                ? tr(locale, `${inherited.budgetMinutes} 分钟`, `${inherited.budgetMinutes} min`)
                : tr(locale, "继承全局预算", "Global budget")}
              {inherited.budgetToolCalls !== null &&
                ` · ${inherited.budgetToolCalls} ${tr(locale, "次工具调用", "tool calls")}`}
            </dd>
            {inherited.gate && (
              <>
                <dt className="text-faint-foreground">{tr(locale, "验证门禁", "Gate")}</dt>
                <dd className="truncate font-mono text-micro text-foreground">{inherited.gate}</dd>
              </>
            )}
            {inherited.resident && (
              <>
                <dt className="text-faint-foreground">{tr(locale, "常驻负责人", "Resident")}</dt>
                <dd className="text-foreground">{inherited.resident}</dd>
              </>
            )}
            <dt className="text-faint-foreground">{tr(locale, "可用路由预设", "Routable presets")}</dt>
            <dd className="min-w-0 break-words font-mono text-micro text-foreground">
              {inherited.routablePresets.length > 0
                ? inherited.routablePresets.join(", ")
                : tr(locale, "自动路由（评级目录加载中或暂无预设）", "Automatic routing (catalog loading or empty)")}
            </dd>
          </dl>

          {!canSubmit && (
            <p className="flex items-center gap-1.5 text-micro text-muted-foreground">
              <Lock size={12} aria-hidden="true" />
              {tr(locale, "只读模式：可查看策略，不能发起新对话。", "Read-only mode: policy is visible, submission is disabled.")}
            </p>
          )}
        </section>

        {canSubmit && (
          <div className="space-y-3">
            <div className="space-y-1">
              <label htmlFor="new-chat-delivery" className="block text-caption font-medium text-foreground">
                {tr(locale, "投递方式", "Delivery mode")}
              </label>
              <select
                id="new-chat-delivery"
                data-testid="new-chat-delivery"
                value={deliveryMode}
                onChange={(event) => setDeliveryMode(event.target.value as MasterMode)}
                className={cx(
                  "h-9 w-full rounded-control border border-surface-border bg-surface px-3 text-caption text-foreground pointer-coarse:h-11",
                  FOCUS_RING,
                )}
              >
                {MASTER_MODES.filter((mode) => mode !== "restart").map((mode) => (
                  <option key={mode} value={mode}>
                    {modeText(mode, locale).label} — {modeText(mode, locale).hint}
                  </option>
                ))}
              </select>
            </div>
            <div className="space-y-1.5">
              <label htmlFor="new-chat-prompt" className="block text-caption font-medium text-foreground">
                {tr(locale, "目标或指令", "Task or message")}
              </label>
              <textarea
                id="new-chat-prompt"
                rows={4}
                value={prompt}
                onChange={(event) => {
                  setPrompt(event.target.value);
                  if (submitError) setSubmitError(null);
                }}
                onKeyDown={(event) => {
                  if (event.key === "Enter" && (event.ctrlKey || event.metaKey) && !event.nativeEvent.isComposing) {
                    event.preventDefault();
                    void submit();
                  }
                }}
                placeholder={tr(
                  locale,
                  "描述要推进的目标、交付物和验收条件…（Ctrl+Enter 发送）",
                  "Describe the goal, deliverable, and acceptance criteria… (Ctrl+Enter to send)",
                )}
                className={cx(
                  "block w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING,
                )}
              />
            </div>
            {submitError && (
              <p role="alert" className="text-caption text-destructive">
                {submitError}
              </p>
            )}
            {delivered && (
              <div
                role="status"
                data-testid="new-chat-delivered"
                className="flex flex-wrap items-center gap-2 rounded-control bg-ok-tint px-3 py-2 text-caption text-success"
              >
                <CheckCircle2 size={14} className="shrink-0" aria-hidden="true" />
                <span>
                  {delivered.woke
                    ? tr(locale, "已唤醒主控并带着项目上下文送达。", "Woke Master and delivered with project context.")
                    : tr(locale, "已带着项目上下文送达，可在项目或对话中跟进。", "Delivered with project context; track progress in Projects or Chat.")}
                </span>
              </div>
            )}
            <div className="flex justify-end gap-2 pt-1">
              <button
                type="button"
                onClick={onClose}
                className={cx(
                  "inline-flex h-9 items-center rounded-control bg-inset px-3 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11",
                  FOCUS_RING,
                )}
              >
                {tr(locale, "关闭", "Close")}
              </button>
              <button
                type="button"
                data-testid="new-chat-submit"
                disabled={busy || prompt.trim() === ""}
                onClick={() => void submit()}
                className={cx(
                  "inline-flex h-9 items-center gap-1.5 rounded-control bg-primary px-4 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                  FOCUS_RING,
                )}
              >
                <SendHorizontal size={13} aria-hidden="true" />
                {busy
                  ? tr(locale, "发送中…", "Sending…")
                  : tr(locale, "发起对话", "Start chat")}
              </button>
            </div>
          </div>
        )}
      </div>
    </Drawer>
  );
}

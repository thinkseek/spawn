import { CheckCircle2, Lock, MessageSquarePlus, SendHorizontal, ShieldCheck } from "lucide-react";
import { useEffect, useMemo, useState, type ReactNode } from "react";

import { postMaster } from "../api";
import { fetchGrading, peekGrading, type GradingCatalog } from "../grading";
import { newKey, textProblem } from "../input";
import { MASTER_MODES, masterBody, masterVerdict, modeText, type MasterMode } from "../master";
import type { Mission } from "../missions";
import { missionName } from "../ordering";
import {
  acceptPolicyLabel,
  canDispatchNewChat,
  composeNewChatDispatch,
  deriveProjectPolicy,
} from "../projectPolicy";
import type { SessionRole } from "../token";
import { BTN_PRIMARY, BTN_SUBTLE, Drawer, FOCUS_RING, NoticeBanner, cx, useLocale } from "./ui";

const SELECT_CLS = cx(
  "h-9 w-full rounded-control border border-surface-border bg-surface px-3 text-foreground pointer-coarse:h-11",
  FOCUS_RING,
);

export function NewChatDialog(p: {
  missions: readonly Mission[];
  initialMissionId: number | null;
  catalog?: GradingCatalog | null;
  role: SessionRole;
  onClose: () => void;
  onDispatched?: (missionId: number | null) => void;
}) {
  const { missions, initialMissionId, catalog, role, onClose, onDispatched } = p;
  const { locale, t } = useLocale();
  const [loadedCatalog, setLoadedCatalog] = useState<GradingCatalog | null>(catalog ?? null);
  useEffect(() => {
    if (catalog !== undefined) {
      setLoadedCatalog(catalog);
      return;
    }
    const controller = new AbortController();
    setLoadedCatalog(peekGrading());
    void fetchGrading(controller.signal).then(
      (next) => {
        if (next) setLoadedCatalog(next);
      },
      () => undefined,
    );
    return () => controller.abort();
  }, [catalog]);

  const selectable = useMemo(
    () => missions.filter((e): e is Mission & { id: number } => e.id !== null),
    [missions],
  );
  const [selectedMissionId, setSelectedMissionId] = useState<number | null>(
    () => initialMissionId ?? selectable[0]?.id ?? null,
  );
  const activeMission = useMemo(
    () => selectable.find((e) => e.id === selectedMissionId) ?? null,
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
    try {
      const reply = await postMaster(
        masterBody(payload.text, payload.mode, newKey(), payload.context),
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
        cause instanceof Error ? cause.message : t("发送失败，请稍后重试。", "Send failed; please retry."),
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
            {t("下发新需求", "New request")}
          </h2>
        </div>
      }
    >
      <div className="min-h-0 flex-1 space-y-4 overflow-y-auto px-4 py-4 sm:px-5">
        <div className="space-y-1.5">
          <label htmlFor="new-chat-project" className="block text-caption font-medium text-foreground">
            {t("所属项目", "Project")}
          </label>
          <select
            id="new-chat-project"
            value={selectedMissionId ?? ""}
            onChange={(e) => {
              setSelectedMissionId(e.target.value ? Number(e.target.value) : null);
              setDelivered(null);
            }}
            className={cx(SELECT_CLS, "text-label")}
          >
            <option value="">
              {t("未绑定项目（使用全局默认策略）", "No project (global defaults)")}
            </option>
            {selectable.map((m) => (
              <option key={m.id} value={m.id}>
                {missionName(m)}
              </option>
            ))}
          </select>
        </div>

        {canSubmit && (
          <div className="space-y-3">
            <div className="space-y-1.5">
              <label htmlFor="new-chat-prompt" className="block text-caption font-medium text-foreground">
                {t("目标、交付物与验收条件", "Goal, deliverable & acceptance criteria")}
              </label>
              <textarea
                id="new-chat-prompt"
                rows={4}
                autoFocus
                value={prompt}
                onChange={(e) => {
                  setPrompt(e.target.value);
                  if (submitError) setSubmitError(null);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.nativeEvent.isComposing) {
                    e.preventDefault();
                    void submit();
                  }
                }}
                placeholder={t(
                  "描述要推进的目标、交付物和验收条件…（⌘/Ctrl+Enter 下发）",
                  "Describe the goal, deliverable, and acceptance criteria… (⌘/Ctrl+Enter to dispatch)",
                )}
                className={cx(
                  "block w-full resize-y rounded-control border border-surface-border bg-surface",
                  "px-3 py-2 text-label text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING,
                )}
              />
            </div>
            <div className="space-y-1">
              <label htmlFor="new-chat-delivery" className="block text-caption font-medium text-foreground">
                {t("投递方式", "Delivery mode")}
              </label>
              <select
                id="new-chat-delivery"
                data-testid="new-chat-delivery"
                value={deliveryMode}
                onChange={(e) => setDeliveryMode(e.target.value as MasterMode)}
                className={cx(SELECT_CLS, "text-caption")}
              >
                {MASTER_MODES.filter((m) => m !== "restart").map((mode) => (
                  <option key={mode} value={mode}>
                    {modeText(mode, locale).label} — {modeText(mode, locale).hint}
                  </option>
                ))}
              </select>
            </div>
            {submitError && (
              <p role="alert" className="text-caption text-destructive">
                {submitError}
              </p>
            )}
            {delivered && (
              <div data-testid="new-chat-delivered">
                <NoticeBanner tone="ok" role="status" icon={<CheckCircle2 size={14} aria-hidden="true" />}>
                  {delivered.woke
                    ? t("已唤醒主控并带着项目上下文送达。", "Woke Master and delivered with project context.")
                    : t(
                        "已带着项目上下文送达，可在项目或对话中跟进。",
                        "Delivered with project context; track progress in Projects or Chat.",
                      )}
                </NoticeBanner>
              </div>
            )}
            <div className="flex justify-end gap-2 pt-1">
              <button
                type="button"
                onClick={onClose}
                className={cx(BTN_SUBTLE, "h-9 bg-inset px-3 shadow-none pointer-coarse:h-11", FOCUS_RING)}
              >
                {t("关闭", "Close")}
              </button>
              <button
                type="button"
                data-testid="new-chat-submit"
                disabled={busy || prompt.trim() === ""}
                onClick={() => void submit()}
                className={cx(BTN_PRIMARY, "h-9 px-4 pointer-coarse:h-11", FOCUS_RING)}
              >
                <SendHorizontal size={13} aria-hidden="true" />
                {busy ? t("下发中…", "Dispatching…") : t("下发需求", "Dispatch")}
              </button>
            </div>
          </div>
        )}

        <section
          aria-label={t("继承的项目策略", "Inherited project policy")}
          data-testid="inherited-policy-card"
          className="space-y-2 rounded-card border border-surface-border bg-inset p-3 text-caption"
        >
          <span className="inline-flex items-center gap-1.5 font-semibold text-foreground">
            <ShieldCheck size={14} className="shrink-0 text-success" aria-hidden="true" />
            {inherited.projectName
              ? t(
                  `已默认继承「${inherited.projectName}」策略`,
                  `Inherits policy from "${inherited.projectName}"`,
                )
              : t("使用全局默认策略", "Using global default policy")}
          </span>
          <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1">
            {(
              [
                [t("验收策略", "Acceptance"), acceptPolicyLabel(inherited.acceptMode, locale), "text-foreground"],
                [
                  t("预算上限", "Budget ceiling"),
                  <>
                    {inherited.budgetMinutes !== null
                      ? t(`${inherited.budgetMinutes} 分钟`, `${inherited.budgetMinutes} min`)
                      : t("继承全局预算", "Global budget")}
                    {inherited.budgetToolCalls !== null &&
                      ` · ${inherited.budgetToolCalls} ${t("次工具调用", "tool calls")}`}
                  </>,
                  "tnum text-foreground",
                ],
                ...(inherited.gate ? [[t("验证门禁", "Gate"), inherited.gate, "truncate font-mono text-micro text-foreground"]] : []),
                ...(inherited.resident ? [[t("常驻负责人", "Resident"), inherited.resident, "text-foreground"]] : []),
                [
                  t("可用路由预设", "Routable presets"),
                  inherited.routablePresets.length > 0
                    ? inherited.routablePresets.join(", ")
                    : t("自动路由（评级目录加载中或暂无预设）", "Automatic routing (catalog loading or empty)"),
                  "min-w-0 break-words font-mono text-micro text-foreground",
                ],
              ] as Array<[string, ReactNode, string]>
            ).map(([label, val, cls]) => (
              <div key={label} className="contents">
                <dt className="text-faint-foreground">{label}</dt>
                <dd className={cls}>{val}</dd>
              </div>
            ))}
          </dl>
          {!canSubmit && (
            <p className="flex items-center gap-1.5 text-micro text-muted-foreground">
              <Lock size={12} aria-hidden="true" />
              {t(
                "只读模式：可查看策略，不能下发新需求。",
                "Read-only mode: policy is visible, submission is disabled.",
              )}
            </p>
          )}
        </section>
      </div>
    </Drawer>
  );
}

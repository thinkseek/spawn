import { useState } from "react";
import { AlertTriangle, CheckCircle2, RefreshCw, X } from "lucide-react";

import { CLIENT_BUILD_HEAD, requestServiceWorkerUpdate } from "../../buildHead";
import type { Home, UpgradeLifecycle } from "../../homeModel";
import {
  readDismissed,
  skewNoticeKey,
  upgradeImpact,
  upgradeNotice,
  upgradeNoticeKey,
  versionSkew,
  writeDismissed,
  type BehindNode,
  type DivergedNode,
  type VersionSkewStatus,
} from "../../versionSkew";
import { FOCUS_RING, cx, tr, useLocale, useNow, type Locale } from "../ui";

function browserStore(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

const short = (sha: string) => sha.trim().slice(0, 8);

function nodeLabel(node: BehindNode | DivergedNode, locale: Locale): string {
  const version = node.version?.trim() ?? "";
  const base =
    version !== ""
      ? `${node.name} v${version.replace(/^v/, "")} (${short(node.sha)})`
      : `${node.name} ${short(node.sha)}`;
  if ("rolloutState" in node && node.rolloutState === "rolled_back") {
    return `${base}${tr(locale, "（已回滚）", " (rolled back)")}`;
  }
  return base;
}

function upgradeText(last: UpgradeLifecycle, home: Home, locale: Locale): string {
  switch (last.kind) {
    case "pending":
    case "trial_prepared": {
      const impact = upgradeImpact(home);
      return tr(
        locale,
        `升级 ${last.update_id} 进行中：${last.from_version} → ${last.to_version}。影响：${impact.runningAgents} 个运行中智能体、${impact.inFlightTasks} 个在途任务，节点 ${impact.nodes.join("、")}；重启期间界面短暂中断，重启后自动续跑，探针失败将自动回滚。`,
        `Upgrade ${last.update_id} under way: ${last.from_version} → ${last.to_version}. Impact: ${impact.runningAgents} running agents, ${impact.inFlightTasks} tasks in flight, nodes ${impact.nodes.join(", ")}; the UI pauses briefly while units restart, work resumes afterwards, and a failed probe rolls back.`,
      );
    }
    case "committed":
      return tr(locale, `已成功升级至 ${last.version}（${last.update_id}）。`, `Upgraded to ${last.version} (${last.update_id}).`);
    case "rolled_back":
      return tr(
        locale,
        `升级至 ${last.failed_version} 失败，已自动回滚至 ${last.restored_version}（${last.update_id}）：${last.reason}`,
        `Upgrade to ${last.failed_version} failed and was rolled back to ${last.restored_version} (${last.update_id}): ${last.reason}`,
      );
    case "rollback_failed":
      return tr(
        locale,
        `升级至 ${last.failed_version} 失败，且自动回滚也失败（${last.update_id}）：${last.reason}。需要人工处理。`,
        `Upgrade to ${last.failed_version} failed and so did its rollback (${last.update_id}): ${last.reason}. Needs the owner.`,
      );
  }
}

function skewText(skew: Extract<VersionSkewStatus, { kind: "skewed" }>, locale: Locale): string {
  const parts: string[] = [];
  if (skew.clientSha !== "") {
    parts.push(
      tr(
        locale,
        `本页面为 ${short(skew.clientSha)}，控制面为 ${short(skew.serverSha)}，刷新以加载新版界面`,
        `this page is ${short(skew.clientSha)} while the control plane is ${short(skew.serverSha)}; reload for the new UI`,
      ),
    );
  }
  if (skew.behindNodes.length > 0) {
    const byTag = new Map<string, BehindNode[]>();
    for (const node of skew.behindNodes) {
      const group = byTag.get(node.targetTag);
      if (group) {
        group.push(node);
      } else {
        byTag.set(node.targetTag, [node]);
      }
    }
    const sortedTags = [...byTag.keys()].sort((a, b) => a.localeCompare(b));
    for (const tag of sortedTags) {
      const list = (byTag.get(tag) ?? []).map((node) => nodeLabel(node, locale)).join(", ");
      parts.push(
        tr(locale, `节点版本落后于目标版本 ${tag}：${list}`, `nodes behind node release ${tag}: ${list}`),
      );
    }
  }
  if (skew.divergedNodes.length > 0) {
    const list = skew.divergedNodes.map((node) => nodeLabel(node, locale)).join(", ");
    parts.push(tr(locale, `节点版本不一致：${list}`, `nodes running different builds: ${list}`));
  }
  return `${tr(locale, "版本偏斜：", "Version skew: ")}${parts.join(tr(locale, "；", "; "))}`;
}

const TONE = {
  info: "border-surface-border/70 bg-inset text-foreground",
  success: "border-success/30 bg-success/10 text-foreground",
  warning: "border-warning/30 bg-warning/10 text-foreground",
  danger: "border-destructive/30 bg-destructive/10 text-foreground",
} as const;

function lifecycleTone(last: UpgradeLifecycle): keyof typeof TONE {
  switch (last.kind) {
    case "pending":
    case "trial_prepared":
      return "info";
    case "committed":
      return "success";
    case "rolled_back":
      return "warning";
    case "rollback_failed":
      return "danger";
  }
}

function Notice({
  tone,
  testId,
  text,
  onClose,
  action,
}: {
  tone: keyof typeof TONE;
  testId: string;
  text: string;
  onClose: () => void;
  action?: { label: string; run: () => void };
}) {
  const { locale } = useLocale();
  const Icon = tone === "success" ? CheckCircle2 : tone === "info" ? RefreshCw : AlertTriangle;
  return (
    <div
      role="status"
      data-testid={testId}
      className={cx("flex flex-wrap items-center gap-2 rounded-control border px-3 py-2 text-caption", TONE[tone])}
    >
      <Icon size={14} className="shrink-0" aria-hidden="true" />
      <span className="min-w-0 flex-1 break-words">{text}</span>
      {action && (
        <button
          type="button"
          onClick={action.run}
          className={cx("rounded-control bg-primary px-2.5 py-1 font-medium text-primary-foreground hover:opacity-90", FOCUS_RING)}
        >
          {action.label}
        </button>
      )}
      <button
        type="button"
        aria-label={tr(locale, "关闭此提示", "Dismiss this notice")}
        onClick={onClose}
        className={cx("rounded-control p-1 text-muted-foreground hover:bg-surface-hover", FOCUS_RING)}
      >
        <X size={14} aria-hidden="true" />
      </button>
    </div>
  );
}

/** Home's upgrade outcome (by `update_id`) and version-skew notices, each
 *  closed by its own event (#623). */
export function UpgradeNotices({ home }: { home: Home }) {
  const { locale } = useLocale();
  const now = useNow(60_000);
  const [dismissed, setDismissed] = useState(() => readDismissed(browserStore()));
  const close = (key: string) => setDismissed(writeDismissed(browserStore(), key));
  const last = upgradeNotice(home.upgrade?.last ?? null, now, dismissed);
  const skew = versionSkew(CLIENT_BUILD_HEAD, home.upgrade);
  const skewKey = skew.kind === "skewed" ? skewNoticeKey(skew) : null;
  if (last === null && (skewKey === null || dismissed.has(skewKey))) return null;
  return (
    <div className="flex flex-col gap-2" data-testid="upgrade-notices">
      {last && (
        <Notice
          tone={lifecycleTone(last)}
          testId={`upgrade-notice-${last.kind}`}
          text={upgradeText(last, home, locale)}
          onClose={() => close(upgradeNoticeKey(last))}
        />
      )}
      {skew.kind === "skewed" && skewKey !== null && !dismissed.has(skewKey) && (
        <Notice
          tone="warning"
          testId="version-skew-notice"
          text={skewText(skew, locale)}
          onClose={() => close(skewKey)}
          action={
            skew.clientSha !== ""
              ? {
                  label: tr(locale, "立即刷新", "Reload now"),
                  run: () => {
                    requestServiceWorkerUpdate();
                    window.location.reload();
                  },
                }
              : undefined
          }
        />
      )}
    </div>
  );
}

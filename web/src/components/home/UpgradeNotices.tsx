import { useEffect, useMemo, useState } from "react";
import { AlertTriangle, CheckCircle2, RefreshCw } from "lucide-react";

import { browserStorage } from "../../browserStorage";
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
import { BTN_PRIMARY, CloseBtn, FOCUS_RING, NoticeBanner, cx, tr, useLocale, useNow, type Locale, type Tone } from "../ui";

const short = (sha: string) => sha.trim().slice(0, 8);

function nodeLabel(node: BehindNode | DivergedNode, locale: Locale): string {
  const version = node.version?.trim() ?? "";
  const base = version ? `${node.name} v${version.replace(/^v/, "")} (${short(node.sha)})` : `${node.name} ${short(node.sha)}`;
  return "rolloutState" in node && node.rolloutState === "rolled_back"
    ? `${base}${tr(locale, "（已回滚）", " (rolled back)")}`
    : base;
}

function upgradeText(last: UpgradeLifecycle, home: Home, locale: Locale): string {
  switch (last.kind) {
    case "pending":
    case "trial_prepared": {
      const impact = upgradeImpact(home);
      return tr(
        locale,
        `升级进行中：${last.from_version} → ${last.to_version}。` +
          `影响：${impact.runningAgents} 个运行中智能体、${impact.inFlightTasks} 个在途任务，` +
          `节点 ${impact.nodes.join("、")}；重启期间界面短暂中断，重启后自动续跑，探针失败将自动回滚。`,
        `Upgrade under way: ${last.from_version} → ${last.to_version}. ` +
          `Impact: ${impact.runningAgents} running agents, ${impact.inFlightTasks} tasks in flight, ` +
          `nodes ${impact.nodes.join(", ")}; the UI pauses briefly while units restart, ` +
          `work resumes afterwards, and a failed probe rolls back.`,
      );
    }
    case "committed":
      return tr(locale, `已成功升级至 ${last.version}。`, `Upgraded to ${last.version}.`);
    case "rolled_back":
      return tr(
        locale,
        `升级至 ${last.failed_version} 失败，已自动回滚至 ${last.restored_version}：${last.reason}`,
        `Upgrade to ${last.failed_version} failed and was rolled back to ${last.restored_version}: ${last.reason}`,
      );
    case "rollback_failed":
      return tr(
        locale,
        `升级至 ${last.failed_version} 失败，且自动回滚也失败：${last.reason}。需要人工处理。`,
        `Upgrade to ${last.failed_version} failed and so did its rollback: ${last.reason}. Needs the owner.`,
      );
  }
}

function skewText(skew: Extract<VersionSkewStatus, { kind: "skewed" }>, locale: Locale): string {
  const parts: string[] = [];
  if (skew.clientSha) {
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
      const list = byTag.get(node.targetTag) ?? [];
      list.push(node);
      byTag.set(node.targetTag, list);
    }
    for (const tag of [...byTag.keys()].sort((a, b) => a.localeCompare(b))) {
      const list = (byTag.get(tag) ?? []).map((n) => nodeLabel(n, locale)).join(", ");
      parts.push(tr(locale, `节点版本落后于目标版本 ${tag}：${list}`, `nodes behind node release ${tag}: ${list}`));
    }
  }
  if (skew.divergedNodes.length > 0) {
    const list = skew.divergedNodes.map((n) => nodeLabel(n, locale)).join(", ");
    parts.push(tr(locale, `节点版本不一致：${list}`, `nodes running different builds: ${list}`));
  }
  return `${tr(locale, "版本偏斜：", "Version skew: ")}${parts.join(tr(locale, "；", "; "))}`;
}

const LIFECYCLE_TONE: Record<UpgradeLifecycle["kind"], Tone> = {
  pending: "idle",
  trial_prepared: "idle",
  committed: "ok",
  rolled_back: "warn",
  rollback_failed: "fail",
};

function Notice(p: {
  tone: Tone;
  testId: string;
  text: string;
  title?: string;
  onClose: () => void;
  action?: { label: string; run: () => void };
}) {
  const { locale } = useLocale();
  const Icon = p.tone === "ok" ? CheckCircle2 : p.tone === "idle" ? RefreshCw : AlertTriangle;
  return (
    <div data-testid={p.testId}>
      <NoticeBanner
        tone={p.tone}
        align="center"
        role="status"
        icon={<Icon size={14} aria-hidden="true" />}
      >
        <div className="flex flex-wrap items-center gap-2 text-foreground">
          <span className="min-w-0 flex-1 break-words leading-snug" title={p.title}>{p.text}</span>
          {p.action && (
            <button type="button" onClick={p.action.run} className={cx(BTN_PRIMARY, "h-7 px-2.5", FOCUS_RING)}>
              {p.action.label}
            </button>
          )}
          <CloseBtn onClick={p.onClose} label={tr(locale, "关闭此提示", "Dismiss this notice")} size={14} />
        </div>
      </NoticeBanner>
    </div>
  );
}

// The key the auto-update effect reacts to: set only while this page's build is behind the
// control plane. Node-only skew has no client shell to refresh.
export const skewAutoUpdateKey = (skew: VersionSkewStatus): string | null =>
  skew.kind === "skewed" && skew.clientSha ? skewNoticeKey(skew) : null;

export function UpgradeNotices({ home }: { home: Home }) {
  const { locale } = useLocale();
  const now = useNow(60_000);
  const [dismissed, setDismissed] = useState(() => readDismissed(browserStorage()));
  const close = (key: string) => setDismissed(writeDismissed(browserStorage(), key));
  const last = upgradeNotice(home.upgrade?.last ?? null, now, dismissed);
  const { skew, skewKey } = useMemo(() => {
    const s = versionSkew(CLIENT_BUILD_HEAD, home.upgrade);
    return { skew: s, skewKey: s.kind === "skewed" ? skewNoticeKey(s) : null };
  }, [home.upgrade]);
  // An open tab used to pick up a release only after a manual tab switch. Ask sw.js for the new
  // shell as soon as the skew is seen; main.tsx reloads on the resulting controllerchange.
  const autoUpdateKey = skewAutoUpdateKey(skew);
  useEffect(() => {
    if (autoUpdateKey !== null) requestServiceWorkerUpdate();
  }, [autoUpdateKey]);
  if (last === null && (skewKey === null || dismissed.has(skewKey))) return null;
  return (
    <div className="flex flex-col gap-2" data-testid="upgrade-notices">
      {last && (
        <Notice
          tone={LIFECYCLE_TONE[last.kind]}
          testId={`upgrade-notice-${last.kind}`}
          text={upgradeText(last, home, locale)}
          title={last.update_id}
          onClose={() => close(upgradeNoticeKey(last))}
        />
      )}
      {skew.kind === "skewed" && skewKey !== null && !dismissed.has(skewKey) && (
        <Notice
          tone="warn"
          testId="version-skew-notice"
          text={skewText(skew, locale)}
          onClose={() => close(skewKey)}
          action={
            skew.clientSha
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

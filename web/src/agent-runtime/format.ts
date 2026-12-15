// Observability formatting and view-model helpers (ZH / EN).
import { tr, type Locale } from "../i18n.ts";
import type { AgentHealth, SessionDiscoveryStatus } from "./types.ts";

export type ObservabilityBadgeTone =
  | "neutral"
  | "info"
  | "success"
  | "warning"
  | "danger"
  | "purple";

export function formatRssKib(kib: number): string {
  const safe = Math.max(0, Math.round(kib));
  if (safe < 1024) return `${safe} KiB`;
  const mib = safe / 1024;
  return mib < 1024
    ? mib >= 100
      ? `${Math.round(mib)} MiB`
      : `${mib.toFixed(1)} MiB`
    : `${(mib / 1024).toFixed(2)} GiB`;
}

export function formatTokenCount(tokens: number): string {
  const safe = Math.max(0, Math.round(tokens));
  if (safe < 1_000) return String(safe);
  return safe < 1_000_000 ? `${(safe / 1_000).toFixed(1)}k` : `${(safe / 1_000_000).toFixed(2)}M`;
}

export function formatDurationCompact(ms: number): string {
  const safe = Math.max(0, Math.round(ms));
  if (safe < 1_000) return `${safe}ms`;
  if (safe < 60_000) return `${(safe / 1_000).toFixed(1)}s`;
  const mins = Math.floor(safe / 60_000);
  const secs = Math.floor((safe % 60_000) / 1_000);
  if (safe < 3_600_000) return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
  const hrs = Math.floor(safe / 3_600_000);
  const rem = Math.floor((safe % 3_600_000) / 60_000);
  return rem > 0 ? `${hrs}h ${rem}m` : `${hrs}h`;
}

export function describeAgentHealth(
  health: AgentHealth,
  locale: Locale,
): { label: string; detail: string | null; tone: ObservabilityBadgeTone; live: boolean } {
  const mk = (
    zh: string,
    en: string,
    tone: ObservabilityBadgeTone,
    detail: string | null = null,
    live = false,
  ) => ({ label: tr(locale, zh, en), detail, tone, live });
  switch (health.health) {
    case "healthy":
      return mk("健康在线", "Healthy", "success");
    case "busy":
      return mk("运行中", "Busy", "info", null, true);
    case "blocked":
      return mk("等待确认", "Blocked", "warning", health.rule);
    case "stalled": {
      const d = formatDurationCompact(health.silent_ms);
      return mk("疑似停滞", "Stalled", "warning", tr(locale, `静默 ${d}`, `silent ${d}`));
    }
    case "erroring":
      return mk(
        "异常出错",
        "Erroring",
        "danger",
        tr(locale, `${health.error_count} 项错误`, `${health.error_count} errors`),
      );
    case "degraded":
      return mk("观测降级", "Degraded", "warning", health.reason);
    case "exited":
      return mk("已退出", "Exited", "neutral");
  }
}

export function describeSessionDiscovery(
  status: SessionDiscoveryStatus,
  locale: Locale,
): { label: string; detail: string | null; tone: ObservabilityBadgeTone } {
  const mk = (zh: string, en: string, tone: ObservabilityBadgeTone, detail: string | null = null) => ({
    label: tr(locale, zh, en),
    detail,
    tone,
  });
  switch (status.status) {
    case "attached":
      return mk("已挂载会话", "Session Attached", "success", `${status.method} · ${status.confidence}`);
    case "no_live_pid":
      return mk("无活跃 PID", "No Live PID", "neutral");
    case "remote_terminal_unscanned":
      return mk("远端未扫描", "Remote Unscanned", "info");
    case "no_matching_session_file":
      return mk(
        "未匹配会话日志",
        "No Session File",
        "neutral",
        tr(locale, `已扫描 ${status.scanned_roots} 个目录`, `scanned ${status.scanned_roots} roots`),
      );
    case "read_failed":
      return mk("读取失败", "Read Failed", "warning", status.reason);
  }
}

// Observability formatting and view-model helpers (ZH / EN).

import { tr, type Locale } from "../i18n.ts";
import type { AgentHealth, FusedAgentEvent, SessionDiscoveryStatus } from "./types.ts";

// ---------------------------------------------------------------------------
// Observability Formatting & View-Model Helpers (ZH / EN)
// ---------------------------------------------------------------------------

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
  if (mib < 1024) {
    return mib >= 100 ? `${Math.round(mib)} MiB` : `${mib.toFixed(1)} MiB`;
  }
  return `${(mib / 1024).toFixed(2)} GiB`;
}

export function formatTokenCount(tokens: number): string {
  const safe = Math.max(0, Math.round(tokens));
  if (safe < 1_000) return String(safe);
  if (safe < 1_000_000) return `${(safe / 1_000).toFixed(1)}k`;
  return `${(safe / 1_000_000).toFixed(2)}M`;
}

export function formatDurationCompact(ms: number): string {
  const safe = Math.max(0, Math.round(ms));
  if (safe < 1_000) return `${safe}ms`;
  if (safe < 60_000) return `${(safe / 1_000).toFixed(1)}s`;
  const mins = Math.floor(safe / 60_000);
  const secs = Math.floor((safe % 60_000) / 1_000);
  if (safe < 3_600_000) return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
  const hrs = Math.floor(safe / 3_600_000);
  const remMins = Math.floor((safe % 3_600_000) / 60_000);
  return remMins > 0 ? `${hrs}h ${remMins}m` : `${hrs}h`;
}

export function describeAgentHealth(
  health: AgentHealth,
  locale: Locale,
): {
  label: string;
  detail: string | null;
  tone: ObservabilityBadgeTone;
  live: boolean;
} {
  switch (health.health) {
    case "healthy":
      return {
        label: tr(locale, "健康在线", "Healthy"),
        detail: null,
        tone: "success",
        live: false,
      };
    case "busy":
      return {
        label: tr(locale, "运行中", "Busy"),
        detail: null,
        tone: "info",
        live: true,
      };
    case "blocked":
      return {
        label: tr(locale, "等待确认", "Blocked"),
        detail: health.rule,
        tone: "warning",
        live: false,
      };
    case "stalled":
      return {
        label: tr(locale, "疑似停滞", "Stalled"),
        detail: tr(
          locale,
          `静默 ${formatDurationCompact(health.silent_ms)}`,
          `silent ${formatDurationCompact(health.silent_ms)}`,
        ),
        tone: "warning",
        live: false,
      };
    case "erroring":
      return {
        label: tr(locale, "异常出错", "Erroring"),
        detail: tr(
          locale,
          `${health.error_count} 项错误`,
          `${health.error_count} errors`,
        ),
        tone: "danger",
        live: false,
      };
    case "degraded":
      return {
        label: tr(locale, "观测降级", "Degraded"),
        detail: health.reason,
        tone: "warning",
        live: false,
      };
    case "exited":
      return {
        label: tr(locale, "已退出", "Exited"),
        detail: null,
        tone: "neutral",
        live: false,
      };
  }
}

export function describeSessionDiscovery(
  status: SessionDiscoveryStatus,
  locale: Locale,
): {
  label: string;
  detail: string | null;
  tone: ObservabilityBadgeTone;
} {
  switch (status.status) {
    case "attached":
      return {
        label: tr(locale, "已挂载会话", "Session Attached"),
        detail: `${status.method} · ${status.confidence}`,
        tone: "success",
      };
    case "no_live_pid":
      return {
        label: tr(locale, "无活跃 PID", "No Live PID"),
        detail: null,
        tone: "neutral",
      };
    case "remote_terminal_unscanned":
      return {
        label: tr(locale, "远端未扫描", "Remote Unscanned"),
        detail: null,
        tone: "info",
      };
    case "no_matching_session_file":
      return {
        label: tr(locale, "未匹配会话日志", "No Session File"),
        detail: tr(
          locale,
          `已扫描 ${status.scanned_roots} 个目录`,
          `scanned ${status.scanned_roots} roots`,
        ),
        tone: "neutral",
      };
    case "read_failed":
      return {
        label: tr(locale, "读取失败", "Read Failed"),
        detail: status.reason,
        tone: "warning",
      };
  }
}

export function describeFusedEvent(
  event: FusedAgentEvent,
  locale: Locale,
): {
  badge: string;
  tone: ObservabilityBadgeTone;
  text: string;
  detail: string | null;
} {
  const k = event.kind;
  switch (k.kind) {
    case "session_meta":
      return {
        badge: "meta",
        tone: "purple",
        text: [k.engine, k.model, k.cli_version].filter(Boolean).join(" · ") || tr(locale, "会话元数据", "Session metadata"),
        detail: k.cwd,
      };
    case "turn_started":
      return {
        badge: "turn+",
        tone: "info",
        text: tr(locale, "回合开始", "Turn started"),
        detail: k.turn_id,
      };
    case "turn_completed":
      return {
        badge: k.error ? "turn!" : "turn✓",
        tone: k.error ? "danger" : "success",
        text: k.error
          ? tr(locale, `回合失败：${k.error}`, `Turn failed: ${k.error}`)
          : tr(locale, "回合完成", "Turn completed"),
        detail: k.duration_ms !== null ? formatDurationCompact(k.duration_ms) : k.turn_id,
      };
    case "user_input":
      return {
        badge: tr(locale, "输入", "input"),
        tone: "neutral",
        text: k.summary,
        detail: null,
      };
    case "thinking":
      return {
        badge: tr(locale, "思考", "think"),
        tone: "purple",
        text: k.summary,
        detail: k.duration_ms !== null ? formatDurationCompact(k.duration_ms) : null,
      };
    case "assistant_message":
      return {
        badge: tr(locale, "回复", "reply"),
        tone: "info",
        text: k.summary,
        detail: null,
      };
    case "tool_started":
      return {
        badge: `⚙ ${k.tool_name}`,
        tone: "info",
        text: k.summary || k.tool_name,
        detail: k.tool_call_id,
      };
    case "tool_completed":
      return {
        badge: `${k.ok ? "✓" : "✕"} ${k.tool_name}`,
        tone: k.ok ? "success" : "danger",
        text: k.summary || k.tool_name,
        detail: k.duration_ms !== null ? formatDurationCompact(k.duration_ms) : k.tool_call_id,
      };
    case "usage_recorded": {
      const total = `${formatTokenCount(k.input_tokens)}/${formatTokenCount(k.output_tokens)}`;
      return {
        badge: k.cumulative ? "usage∑" : "usage",
        tone: "neutral",
        text: tr(
          locale,
          `输入/输出 ${total}${k.cache_read_tokens > 0 ? ` · 缓存读 ${formatTokenCount(k.cache_read_tokens)}` : ""}`,
          `in/out ${total}${k.cache_read_tokens > 0 ? ` · cache ${formatTokenCount(k.cache_read_tokens)}` : ""}`,
        ),
        detail: k.model,
      };
    }
    case "prompt_blocked":
      return {
        badge: tr(locale, "阻塞", "blocked"),
        tone: "warning",
        text: `${k.rule} (${k.choices_count})`,
        detail: null,
      };
    case "process_state":
      return {
        badge: "proc",
        tone: k.status === "exited" ? "neutral" : "info",
        text: k.rule ? `${k.status} (${k.rule})` : k.status,
        detail: null,
      };
    case "error_observed":
      return {
        badge: tr(locale, "错误", "error"),
        tone: "danger",
        text: k.message,
        detail: null,
      };
  }
}

// Observability formatting and view-model helpers (ZH / EN).
import { tr, type Locale } from "../i18n.ts";
import type { AgentHealth, FusedAgentEvent, SessionDiscoveryStatus } from "./types.ts";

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

export function describeFusedEvent(
  event: FusedAgentEvent,
  locale: Locale,
): { badge: string; tone: ObservabilityBadgeTone; text: string; detail: string | null } {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const ev = (
    badge: string,
    tone: ObservabilityBadgeTone,
    text: string,
    detail: string | null = null,
  ) => ({ badge, tone, text, detail });
  const optDur = (ms: number | null, fallback: string | null = null) =>
    ms !== null ? formatDurationCompact(ms) : fallback;
  const k = event.kind;
  switch (k.kind) {
    case "session_meta":
      return ev(
        "meta",
        "purple",
        [k.engine, k.model, k.cli_version].filter(Boolean).join(" · ") || t("会话元数据", "Session metadata"),
        k.cwd,
      );
    case "turn_started":
      return ev("turn+", "info", t("回合开始", "Turn started"), k.turn_id);
    case "turn_completed":
      return ev(
        k.error ? "turn!" : "turn✓",
        k.error ? "danger" : "success",
        k.error ? t(`回合失败：${k.error}`, `Turn failed: ${k.error}`) : t("回合完成", "Turn completed"),
        optDur(k.duration_ms, k.turn_id),
      );
    case "user_input":
      return ev(t("输入", "input"), "neutral", k.summary);
    case "thinking":
      return ev(t("思考", "think"), "purple", k.summary, optDur(k.duration_ms));
    case "assistant_message":
      return ev(t("回复", "reply"), "info", k.summary);
    case "tool_started":
      return ev(`⚙ ${k.tool_name}`, "info", k.summary || k.tool_name, k.tool_call_id);
    case "tool_completed":
      return ev(
        `${k.ok ? "✓" : "✕"} ${k.tool_name}`,
        k.ok ? "success" : "danger",
        k.summary || k.tool_name,
        optDur(k.duration_ms, k.tool_call_id),
      );
    case "usage_recorded": {
      const total = `${formatTokenCount(k.input_tokens)}/${formatTokenCount(k.output_tokens)}`;
      const cache = k.cache_read_tokens > 0 ? formatTokenCount(k.cache_read_tokens) : null;
      return ev(
        k.cumulative ? "usage∑" : "usage",
        "neutral",
        t(
          `输入/输出 ${total}${cache ? ` · 缓存读 ${cache}` : ""}`,
          `in/out ${total}${cache ? ` · cache ${cache}` : ""}`,
        ),
        k.model,
      );
    }
    case "prompt_blocked":
      return ev(t("阻塞", "blocked"), "warning", `${k.rule} (${k.choices_count})`);
    case "process_state":
      return ev("proc", k.status === "exited" ? "neutral" : "info", k.rule ? `${k.status} (${k.rule})` : k.status);
    case "error_observed":
      return ev(t("错误", "error"), "danger", k.message);
  }
}

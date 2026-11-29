import { Eye, EyeOff, Laptop, LockKeyhole, Orbit } from "lucide-react";
import { useId, useMemo, useState } from "react";
import type { FormEvent } from "react";

import { bindDeviceCookieWithToken, setServeToken, verifyAndApplyToken } from "../api";
import { suggestDefaultDeviceLabel } from "../deviceAuth";
import type { AuthPromptReason } from "../token";
import { LocaleSwitch, ThemeSwitch } from "./Sidebar";
import { FOCUS_RING, cx, tr, useLocale } from "./ui";

interface TokenGateProps {
  reason: AuthPromptReason;
  problem: string | null;
  hasStoredToken: boolean;
  onAuthenticated: () => void;
  onClearStoredAndRetry: () => Promise<boolean>;
}

/**
 * Centered token-only login gate shown whenever `spawn serve` requires bearer auth.
 * Supports one-time authentication that upgrades into a 10-year HttpOnly device cookie
 * (clearing any secret from `localStorage` once the browser is seen to send the cookie back),
 * with automatic fallback to standard bearer verification when the browser keeps no cookie,
 * the token is a read-only viewer token or Postgres device persistence is unavailable.
 */
export function TokenGate({
  reason,
  problem,
  hasStoredToken,
  onAuthenticated,
  onClearStoredAndRetry,
}: TokenGateProps) {
  const { locale } = useLocale();
  const inputId = useId();
  const rememberId = useId();
  const deviceLabelId = useId();
  const [token, setToken] = useState("");
  const [rememberDevice, setRememberDevice] = useState(true);
  const [deviceLabel, setDeviceLabel] = useState("");
  const [visible, setVisible] = useState(false);
  const [busy, setBusy] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [clearedNote, setClearedNote] = useState<string | null>(null);
  const host = typeof window !== "undefined" ? window.location.host : "";
  const defaultDeviceName = useMemo(
    () =>
      suggestDefaultDeviceLabel(
        typeof navigator !== "undefined" ? navigator.userAgent : null,
      ),
    [],
  );

  const reasonNotice =
    reason === "rejected_token"
      ? tr(
          locale,
          "当前保存的凭据无效、已过期或已被吊销，请重新输入。",
          "Saved credentials are invalid, expired, or revoked. Please sign in again.",
        )
      : reason === "invalid_token"
        ? tr(
            locale,
            "提供的 Token 格式无效，请输入有效的访问 Token。",
            "Invalid token format. Please enter a valid access token.",
          )
        : null;

  const statusNote = error ?? clearedNote ?? reasonNotice ?? problem;

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (busy || clearing) return;
    setBusy(true);
    setError(null);
    setClearedNote(null);
    try {
      if (rememberDevice) {
        const bind = await bindDeviceCookieWithToken(token, {
          label: deviceLabel.trim() || undefined,
        });
        if (bind.kind === "bound") {
          // The browser sent the HttpOnly cookie back: it holds the
          // credential now, so any secret saved in localStorage goes.
          setServeToken(null);
          setToken("");
          onAuthenticated();
          return;
        }
        if (bind.kind === "refused" && bind.status === 401) {
          setError(
            tr(
              locale,
              "Token 无效或已过期，请核对后重试。",
              "Token rejected or expired. Please check and try again.",
            ),
          );
          return;
        }
        if (bind.kind === "refused" && bind.status === 400) {
          setError(bind.message);
          return;
        }
        // The cookie was not kept, or this token binds none (a read-only
        // viewer token, no device store): the token itself signs in below
        // and stays saved.
      }

      const verdict = await verifyAndApplyToken(token);
      if (verdict.ok) {
        setToken("");
        onAuthenticated();
        return;
      }
      setError(verdict.message);
    } finally {
      setBusy(false);
    }
  };

  const handleClearAndRetry = async () => {
    if (busy || clearing) return;
    setClearing(true);
    setError(null);
    setClearedNote(null);
    try {
      setToken("");
      const stillNeedsToken = await onClearStoredAndRetry();
      if (stillNeedsToken) {
        setClearedNote(
          tr(
            locale,
            "已清除本地旧 Token；当前服务端仍需输入有效 Token。",
            "Cleared saved token; server still requires valid credentials.",
          ),
        );
      }
    } finally {
      setClearing(false);
    }
  };

  return (
    <div className="h-dvh w-full overflow-y-auto bg-page-canvas text-label text-foreground">
      <div className="flex min-h-full flex-col">
        <header className="flex shrink-0 items-center justify-end gap-2 px-4 pt-3 sm:px-6 sm:pt-4">
          <LocaleSwitch compact />
          <ThemeSwitch />
        </header>

        <main className="flex flex-1 items-center justify-center px-4 py-4 sm:px-6">
          <section
            aria-labelledby="token-gate-title"
            className="w-full max-w-[420px] rounded-card bg-surface p-6 shadow-card sm:p-7"
          >
            <div className="flex items-center gap-3">
              <span className="grid size-9 shrink-0 place-items-center rounded-control border border-border-strong bg-inset text-foreground">
                <Orbit size={18} strokeWidth={2} />
              </span>
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <span className="text-body font-semibold tracking-tight text-foreground">
                    Spawn
                  </span>
                  {host && (
                    <span className="truncate rounded-chip bg-muted px-1.5 py-0.5 font-mono text-micro text-muted-foreground">
                      {host}
                    </span>
                  )}
                </div>
                <p className="mt-0.5 text-caption text-muted-foreground">
                  {tr(
                    locale,
                    "输入唯一访问令牌或设备配对凭据（无需用户名）",
                    "Single access token or device pairing token (no username)",
                  )}
                </p>
              </div>
            </div>

            <h1
              id="token-gate-title"
              className="mt-5 text-title font-semibold tracking-tight text-foreground"
            >
              {tr(locale, "登录 Spawn 控制台", "Sign in to Spawn")}
            </h1>

            <form onSubmit={(event) => void handleSubmit(event)} className="mt-4 space-y-4">
              <div>
                <label
                  htmlFor={inputId}
                  className="mb-1.5 flex items-center gap-1.5 text-caption font-medium text-muted-foreground"
                >
                  <LockKeyhole size={12} aria-hidden="true" />
                  {tr(locale, "访问令牌 (Token)", "Access Token")}
                </label>
                <div className="relative flex items-center rounded-control bg-inset shadow-inset-field ring-1 ring-inset ring-line transition-[background-color,box-shadow] focus-within:bg-surface focus-within:shadow-raised focus-within:ring-ring">
                  <input
                    id={inputId}
                    type={visible ? "text" : "password"}
                    value={token}
                    disabled={busy}
                    autoFocus
                    autoComplete="current-password"
                    autoCapitalize="off"
                    autoCorrect="off"
                    spellCheck={false}
                    placeholder={tr(
                      locale,
                      "粘贴 SPAWN_SERVE_TOKEN 或 sd1....",
                      "Paste SPAWN_SERVE_TOKEN or sd1....",
                    )}
                    onChange={(event) => {
                      setToken(event.target.value);
                      if (error) setError(null);
                    }}
                    className="h-11 w-full min-w-0 bg-transparent pr-10 pl-3 font-mono text-body text-foreground placeholder:font-sans placeholder:text-faint-foreground focus:outline-none disabled:cursor-not-allowed"
                  />
                  <button
                    type="button"
                    onClick={() => setVisible((current) => !current)}
                    aria-label={visible ? tr(locale, "隐藏 Token", "Hide token") : tr(locale, "显示 Token", "Show token")}
                    title={visible ? tr(locale, "隐藏 Token", "Hide token") : tr(locale, "显示 Token", "Show token")}
                    className={cx(
                      "absolute right-1.5 grid size-8 place-items-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                      FOCUS_RING,
                    )}
                  >
                    {visible ? <EyeOff size={15} /> : <Eye size={15} />}
                  </button>
                </div>
              </div>

              <div className="rounded-control bg-inset p-3 shadow-hairline">
                <label
                  htmlFor={rememberId}
                  className="flex cursor-pointer items-start gap-2.5 select-none"
                >
                  <input
                    id={rememberId}
                    type="checkbox"
                    checked={rememberDevice}
                    disabled={busy || clearing}
                    onChange={(event) => setRememberDevice(event.target.checked)}
                    className="mt-0.5 size-4 shrink-0 rounded border-border-strong accent-[var(--primary)]"
                  />
                  <span className="min-w-0">
                    <span className="block text-label font-medium text-foreground">
                      {tr(locale, "记住此设备（10年免登）", "Remember this device (10 years)")}
                    </span>
                    <span className="mt-0.5 block text-caption text-muted-foreground">
                      {tr(
                        locale,
                        "签发独立设备凭据并写入 HttpOnly Cookie，可随时在「设备管理」中单独吊销。",
                        "Issues a revocable per-device credential in an HttpOnly cookie instead of storing raw secrets in localStorage.",
                      )}
                    </span>
                  </span>
                </label>

                {rememberDevice && (
                  <div className="mt-2.5 border-t border-surface-border pt-2.5">
                    <label
                      htmlFor={deviceLabelId}
                      className="mb-1 flex items-center gap-1.5 text-caption font-medium text-muted-foreground"
                    >
                      <Laptop size={12} aria-hidden="true" />
                      {tr(locale, "设备名称（可选）", "Device name (optional)")}
                    </label>
                    <input
                      id={deviceLabelId}
                      type="text"
                      value={deviceLabel}
                      maxLength={80}
                      disabled={busy || clearing}
                      placeholder={defaultDeviceName}
                      onChange={(event) => setDeviceLabel(event.target.value)}
                      className="h-9 w-full rounded-control bg-surface px-2.5 text-label text-foreground shadow-inset-field ring-1 ring-inset ring-line placeholder:text-faint-foreground focus:ring-ring focus:outline-none disabled:cursor-not-allowed"
                    />
                  </div>
                )}
              </div>

              {statusNote && (
                <p
                  role={error ? "alert" : "status"}
                  className={cx(
                    "rounded-control px-3 py-2 text-caption",
                    error || reason === "rejected_token"
                      ? "bg-fail-tint text-destructive"
                      : "bg-wait-tint text-warning",
                  )}
                >
                  {statusNote}
                </p>
              )}

              <button
                type="submit"
                disabled={busy || clearing}
                className={cx(
                  "inline-flex h-11 w-full items-center justify-center rounded-control bg-primary px-4 text-body font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                {busy
                  ? tr(locale, "正在验证并授权设备…", "Verifying credentials…")
                  : tr(locale, "进入控制台", "Sign in to Dashboard")}
              </button>

              {hasStoredToken && (
                <button
                  type="button"
                  disabled={busy || clearing}
                  onClick={() => void handleClearAndRetry()}
                  className={cx(
                    "inline-flex h-11 w-full items-center justify-center rounded-control bg-inset px-4 text-caption font-medium text-muted-foreground shadow-hairline transition-colors hover:bg-surface-hover hover:text-foreground disabled:cursor-not-allowed disabled:opacity-50",
                    FOCUS_RING,
                  )}
                >
                  {clearing
                    ? tr(locale, "正在清除并重探…", "Clearing stored token…")
                    : tr(locale, "清除已存 Token / 尝试免登连接", "Clear saved token & retry")}
                </button>
              )}
            </form>

            <p className="mt-4 text-caption leading-relaxed text-faint-foreground">
              {tr(
                locale,
                "可在服务端 spawn.env 查看 SPAWN_SERVE_TOKEN，或在其他已授权设备的「设备管理」中生成免登配对链接 /#token=sd1....。",
                "Find SPAWN_SERVE_TOKEN in spawn.env, or generate a /#token=sd1.... pairing link from Device Management on an authorized browser.",
              )}
            </p>
          </section>
        </main>
      </div>
    </div>
  );
}

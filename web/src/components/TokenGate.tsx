import { Eye, EyeOff, Laptop, LockKeyhole, Orbit } from "lucide-react";
import { useId, useMemo, useState, type FormEvent, type ReactNode } from "react";

import {
  bindDeviceCookieWithToken,
  getAuthEpoch,
  getAuthSyncEpoch,
  getServeToken,
  setServeToken,
  verifyAndApplyToken,
} from "../api";
import {
  shouldCompleteGateBind,
  shouldCompleteGateVerify,
  suggestDefaultDeviceLabel,
} from "../deviceAuth";
import { useMountedRef } from "../hooks/useCommon";
import type { AuthPromptReason } from "../token";
import { LocaleSwitch, ThemeSwitch } from "./Sidebar";
import {
  BTN_PRIMARY,
  BTN_SUBTLE,
  FIELD_INPUT,
  FOCUS_RING,
  NoticeBanner,
  cx,
  useLocale,
} from "./ui";

export function AuthGateShell(p: { maxWidth?: string; ariaLabelledBy?: string; children: ReactNode }) {
  return (
    <div className="h-dvh w-full overflow-y-auto bg-page-canvas text-label text-foreground">
      <div className="flex min-h-full flex-col">
        <header className="flex shrink-0 items-center justify-end gap-2 px-4 pt-3 sm:px-6 sm:pt-4">
          <LocaleSwitch compact />
          <ThemeSwitch />
        </header>
        <main className="flex flex-1 items-center justify-center px-4 py-4 sm:px-6">
          <section
            aria-labelledby={p.ariaLabelledBy}
            className={cx("w-full rounded-card bg-surface p-6 shadow-card sm:p-7", p.maxWidth ?? "max-w-[420px]")}
          >
            {p.children}
          </section>
        </main>
      </div>
    </div>
  );
}

interface TokenGateProps {
  reason: AuthPromptReason;
  problem: string | null;
  hasStoredToken: boolean;
  onAuthenticated: () => void;
  onClearStoredAndRetry: () => Promise<boolean>;
}

export function TokenGate(p: TokenGateProps) {
  const { reason, problem, hasStoredToken, onAuthenticated, onClearStoredAndRetry } = p;
  const { t } = useLocale();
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
  const mountedRef = useMountedRef();
  const host = typeof window !== "undefined" ? window.location.host : "";
  const defaultDeviceName = useMemo(
    () => suggestDefaultDeviceLabel(typeof navigator !== "undefined" ? navigator.userAgent : null),
    [],
  );

  const reasonNotice =
    reason === "rejected_token"
      ? t(
          "当前保存的凭据无效、已过期或已被吊销，请重新输入。",
          "Saved credentials are invalid, expired, or revoked. Please sign in again.",
        )
      : reason === "invalid_token"
        ? t("令牌格式不正确，请重新输入。", "That token doesn't look right. Please enter it again.")
        : null;
  const statusNote = error ?? clearedNote ?? reasonNotice ?? problem;

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (busy || clearing) return;
    setBusy(true);
    setError(null);
    setClearedNote(null);
    let stepEpoch = getAuthEpoch();
    let stepSync = getAuthSyncEpoch();
    try {
      if (rememberDevice) {
        const epochBeforeBind = stepEpoch;
        const syncBeforeBind = stepSync;
        const bind = await bindDeviceCookieWithToken(token, {
          label: deviceLabel.trim() || undefined,
        });
        if (!mountedRef.current || bind.kind === "stale") return;
        if (bind.kind === "bound") {
          if (
            !shouldCompleteGateBind(
              bind,
              epochBeforeBind,
              getAuthEpoch(),
              syncBeforeBind,
              getAuthSyncEpoch(),
            )
          ) {
            return;
          }
          const epochBeforeClear = getAuthEpoch();
          const syncBeforeClear = getAuthSyncEpoch();
          setServeToken(null, { keepLive: true });
          if (
            getServeToken() !== null ||
            getAuthEpoch() !== epochBeforeClear + 1 ||
            getAuthSyncEpoch() !== syncBeforeClear
          ) {
            return;
          }
          setToken("");
          onAuthenticated();
          return;
        }
        if (getAuthEpoch() !== epochBeforeBind || getAuthSyncEpoch() !== syncBeforeBind) return;
        if (bind.kind === "refused" && (bind.status === 401 || bind.status === 400)) {
          setError(
            bind.status === 401
              ? t("令牌无效或已过期，请核对后重试。", "Token rejected or expired. Please check and try again.")
              : bind.message,
          );
          return;
        }
      }

      const epochBeforeVerify = (stepEpoch = getAuthEpoch());
      const syncBeforeVerify = (stepSync = getAuthSyncEpoch());
      const verdict = await verifyAndApplyToken(token);
      if (!mountedRef.current || verdict.kind === "stale") return;
      if (verdict.kind === "applied") {
        if (
          !shouldCompleteGateVerify(
            verdict,
            epochBeforeVerify,
            getAuthEpoch(),
            syncBeforeVerify,
            getAuthSyncEpoch(),
          )
        ) {
          return;
        }
        setToken("");
        onAuthenticated();
        return;
      }
      if (getAuthEpoch() === epochBeforeVerify && getAuthSyncEpoch() === syncBeforeVerify)
        setError(verdict.message);
    } catch (cause) {
      if (mountedRef.current && getAuthEpoch() === stepEpoch && getAuthSyncEpoch() === stepSync) {
        setError(
          cause instanceof Error
            ? cause.message
            : t("登录请求失败，请稍后重试。", "Sign-in request failed; try again."),
        );
      }
    } finally {
      if (mountedRef.current) setBusy(false);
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
      if (mountedRef.current && stillNeedsToken) {
        setClearedNote(
          t(
            "已清除保存的令牌；服务端仍需要有效令牌。",
            "Saved token cleared; the server still needs a valid token.",
          ),
        );
      }
    } finally {
      if (mountedRef.current) setClearing(false);
    }
  };

  const toggleTip = visible ? t("隐藏令牌", "Hide token") : t("显示令牌", "Show token");

  return (
    <AuthGateShell ariaLabelledBy="token-gate-title">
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
                  {t("输入访问令牌或配对令牌", "Enter an access token or a pairing token")}
                </p>
              </div>
            </div>

            <h1
              id="token-gate-title"
              className="mt-5 text-title font-semibold tracking-tight text-foreground"
            >
              {t("登录 Spawn 控制台", "Sign in to Spawn")}
            </h1>

            <form onSubmit={(e) => void handleSubmit(e)} className="mt-4 space-y-4">
              <div>
                <label
                  htmlFor={inputId}
                  className="mb-1.5 flex items-center gap-1.5 text-caption font-medium text-muted-foreground"
                >
                  <LockKeyhole size={12} aria-hidden="true" />
                  {t("访问令牌", "Access token")}
                </label>
                <div
                  className={cx(
                    "relative flex items-center rounded-control bg-inset shadow-inset-field ring-1",
                    "ring-inset ring-line transition-[background-color,box-shadow]",
                    "focus-within:bg-surface focus-within:shadow-raised focus-within:ring-ring",
                  )}
                >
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
                    placeholder={t("粘贴访问令牌或配对令牌", "Paste an access or pairing token")}
                    onChange={(e) => {
                      setToken(e.target.value);
                      if (error) setError(null);
                    }}
                    className={cx(
                      "h-11 w-full min-w-0 bg-transparent pr-10 pl-3 font-mono text-body text-foreground",
                      "placeholder:font-sans placeholder:text-faint-foreground focus:outline-none disabled:cursor-not-allowed",
                    )}
                  />
                  <button
                    type="button"
                    onClick={() => setVisible((v) => !v)}
                    aria-label={toggleTip}
                    title={toggleTip}
                    className={cx(
                      "absolute right-1.5 grid size-8 place-items-center rounded-md text-muted-foreground",
                      "hover:bg-surface-hover hover:text-foreground",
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
                    onChange={(e) => setRememberDevice(e.target.checked)}
                    className="mt-0.5 size-4 shrink-0 rounded border-border-strong accent-[var(--primary)]"
                  />
                  <span className="min-w-0">
                    <span className="block text-label font-medium text-foreground">
                      {t("记住此设备", "Remember this device")}
                    </span>
                    <span className="mt-0.5 block text-caption text-muted-foreground">
                      {t(
                        "下次免密访问；可随时在「设备与访问」中吊销。",
                        "Sign in without a token next time; revoke it any time under Devices & access.",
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
                      {t("设备名称（可选）", "Device name (optional)")}
                    </label>
                    <input
                      id={deviceLabelId}
                      type="text"
                      value={deviceLabel}
                      maxLength={80}
                      disabled={busy || clearing}
                      placeholder={defaultDeviceName}
                      onChange={(e) => setDeviceLabel(e.target.value)}
                      className={cx(FIELD_INPUT, "h-9 w-full disabled:cursor-not-allowed")}
                    />
                  </div>
                )}
              </div>

              {statusNote && (
                <NoticeBanner
                  tone={error || reason === "rejected_token" ? "fail" : "warn"}
                  role={error || problem ? "alert" : "status"}
                >
                  {statusNote}
                </NoticeBanner>
              )}

              <button
                type="submit"
                disabled={busy || clearing}
                className={cx(BTN_PRIMARY, "h-11 w-full px-4 text-body", FOCUS_RING)}
              >
                {busy ? t("正在验证…", "Verifying…") : t("登录", "Sign in")}
              </button>

              {hasStoredToken && (
                <button
                  type="button"
                  disabled={busy || clearing}
                  onClick={() => void handleClearAndRetry()}
                  className={cx(
                    BTN_SUBTLE,
                    "h-11 w-full justify-center bg-inset px-4 disabled:cursor-not-allowed disabled:opacity-50",
                    FOCUS_RING,
                  )}
                >
                  {clearing
                    ? t("正在清除…", "Clearing…")
                    : t("清除已保存的令牌并重试", "Clear saved token and retry")}
                </button>
              )}
            </form>

            <p className="mt-4 text-caption leading-relaxed text-faint-foreground">
              {t(
                "令牌在服务端 spawn.env 的 SPAWN_SERVE_TOKEN 中；也可在已登录设备的「设备与访问」里生成配对链接。",
                "The token is SPAWN_SERVE_TOKEN in the server's spawn.env; or create a pairing link under Devices & access on a signed-in device.",
              )}
            </p>
    </AuthGateShell>
  );
}

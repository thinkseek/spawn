import {
  Check,
  Copy,
  KeyRound,
  Laptop,
  Link2,
  LogOut,
  Pencil,
  Plus,
  RefreshCw,
  ShieldCheck,
  ShieldOff,
  Trash2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import {
  bindCurrentDeviceCookie,
  fetchBoundDevices,
  logoutCurrentDevice,
  mintPairingDevice,
  renameBoundDevice,
  revokeBoundDevice,
  setServeToken,
  type AuthSessionInfo,
  type BindDeviceResponse,
  type DeviceRole,
  type DeviceTokenRecord,
} from "../api";
import { buildDevicePairingUrl, suggestDefaultDeviceLabel } from "../deviceAuth";
import { Ago, Drawer, FOCUS_RING, cx, tr, useLocale } from "./ui";
import { Badge } from "./ui/badge";

export interface DeviceAuthModalProps {
  session: AuthSessionInfo | null;
  hasStoredToken: boolean;
  onClose: () => void;
  onSessionChanged: () => void;
  onSignedOut: () => void;
}

/**
 * Responsive slide-over modal for inspecting current authentication principal,
 * upgrading Bearer login into a 10-year HttpOnly device cookie, minting one-tap
 * pairing links for Android/iPad/phones, renaming devices, and revoking stolen
 * or obsolete devices individually.
 */
export function DeviceAuthModal({
  session,
  hasStoredToken,
  onClose,
  onSessionChanged,
  onSignedOut,
}: DeviceAuthModalProps) {
  const { locale } = useLocale();
  const canMutate = Boolean(session?.can_mutate);

  const [devices, setDevices] = useState<DeviceTokenRecord[]>([]);
  const [includeRevoked, setIncludeRevoked] = useState(false);
  const [loadingDevices, setLoadingDevices] = useState(false);
  const [listError, setListError] = useState<string | null>(null);

  const [bindLabel, setBindLabel] = useState("");
  const [bindingBrowser, setBindingBrowser] = useState(false);
  const [bindFeedback, setBindFeedback] = useState<string | null>(null);

  const [pairLabel, setPairLabel] = useState("");
  const [pairRole, setPairRole] = useState<DeviceRole>("operator");
  const [mintingPair, setMintingPair] = useState(false);
  const [mintError, setMintError] = useState<string | null>(null);
  const [minted, setMinted] = useState<BindDeviceResponse | null>(null);
  const [copiedField, setCopiedField] = useState<"url" | "token" | null>(null);

  const [editingId, setEditingId] = useState<string | null>(null);
  const [editLabel, setEditLabel] = useState("");
  const [savingRenameId, setSavingRenameId] = useState<string | null>(null);

  const [confirmRevokeId, setConfirmRevokeId] = useState<string | null>(null);
  const [revokingId, setRevokingId] = useState<string | null>(null);
  const [signingOut, setSigningOut] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  const defaultLabel = useMemo(
    () =>
      suggestDefaultDeviceLabel(
        typeof navigator !== "undefined" ? navigator.userAgent : null,
      ),
    [],
  );

  const loadDevices = useCallback(async () => {
    if (!canMutate) return;
    setLoadingDevices(true);
    setListError(null);
    const res = await fetchBoundDevices(includeRevoked);
    setLoadingDevices(false);
    if (!res.ok) {
      setListError(
        res.status === 503
          ? tr(
              locale,
              "服务端未启用 Postgres 持久化设备库（SPAWN_DATABASE_URL 未配置或不可用）。",
              "Postgres device store is unavailable on the server.",
            )
          : res.message,
      );
      return;
    }
    setDevices(res.data);
  }, [canMutate, includeRevoked, locale]);

  useEffect(() => {
    void loadDevices();
  }, [loadDevices]);

  const copyText = async (text: string, field: "url" | "token") => {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedField(field);
      window.setTimeout(() => {
        setCopiedField((cur) => (cur === field ? null : cur));
      }, 2_000);
    } catch {
      setActionError(
        tr(
          locale,
          "无法访问系统剪贴板，请手动长按复制。",
          "Clipboard unavailable; please select and copy manually.",
        ),
      );
    }
  };

  const handleBindCurrentBrowser = async () => {
    if (bindingBrowser) return;
    setBindingBrowser(true);
    setBindFeedback(null);
    setActionError(null);
    const bind = await bindCurrentDeviceCookie({
      label: bindLabel.trim() || defaultLabel,
      role: "operator",
      mint_new: false,
    });
    setBindingBrowser(false);
    switch (bind.kind) {
      case "refused":
        setActionError(bind.message);
        return;
      case "cookie_not_kept":
        setActionError(
          bind.left_active === null
            ? tr(
                locale,
                "浏览器未保留 Cookie（可能已禁用 Cookie），本浏览器继续使用已保存的 Token 登录。",
                "This browser did not keep the cookie (cookies may be blocked); it stays signed in with its saved token.",
              )
            : tr(
                locale,
                `浏览器未保留 Cookie，本浏览器继续使用已保存的 Token 登录。为它新建的设备「${bind.device.label}」未能撤销（${bind.left_active.message}），仍处于有效状态，请在下方列表中撤销。`,
                `This browser did not keep the cookie; it stays signed in with its saved token. The device "${bind.device.label}" made for it could not be revoked (${bind.left_active.message}) and is still active: revoke it in the list below.`,
              ),
        );
        void loadDevices();
        return;
      case "bound":
        setServeToken(null, { keepLive: true });
        setBindLabel("");
        setBindFeedback(
          tr(
            locale,
            "当前浏览器已绑定 10 年期 HttpOnly Cookie，本地明文 Token 已清理。",
            "Browser bound to a 10-year HttpOnly cookie; raw localStorage token cleared.",
          ),
        );
        onSessionChanged();
        void loadDevices();
    }
  };

  const handleMintPairing = async () => {
    if (mintingPair || !canMutate) return;
    setMintingPair(true);
    setMintError(null);
    setActionError(null);
    const res = await mintPairingDevice({
      label: pairLabel.trim() || tr(locale, "便携设备", "Mobile device"),
      role: pairRole,
    });
    setMintingPair(false);
    if (!res.ok) {
      setMintError(res.message);
      return;
    }
    setMinted(res.data);
    setPairLabel("");
    void loadDevices();
  };

  const handleSaveRename = async (deviceId: string) => {
    const trimmed = editLabel.trim();
    if (!trimmed || savingRenameId) return;
    setSavingRenameId(deviceId);
    setActionError(null);
    const res = await renameBoundDevice(deviceId, trimmed);
    setSavingRenameId(null);
    if (!res.ok) {
      setActionError(res.message);
      return;
    }
    setEditingId(null);
    setDevices((prev) => prev.map((d) => (d.id === deviceId ? { ...res.data, is_current: d.is_current } : d)));
    if (session?.device?.id === deviceId) {
      onSessionChanged();
    }
  };

  const handleRevoke = async (device: DeviceTokenRecord) => {
    if (revokingId) return;
    setRevokingId(device.id);
    setActionError(null);
    const res = await revokeBoundDevice(device.id);
    setRevokingId(null);
    setConfirmRevokeId(null);
    if (!res.ok) {
      setActionError(res.message);
      return;
    }
    if (device.is_current || session?.device?.id === device.id) {
      await logoutCurrentDevice({ revoke_current: false }).catch(() => undefined);
      setServeToken(null);
      onSignedOut();
      return;
    }
    await loadDevices();
  };

  const handleSignOutCurrent = async (revokeCurrent: boolean) => {
    if (signingOut) return;
    setSigningOut(true);
    setActionError(null);
    await logoutCurrentDevice({ revoke_current: revokeCurrent }).catch(() => undefined);
    setServeToken(null);
    setSigningOut(false);
    onSignedOut();
  };

  const pairingUrl = useMemo(() => {
    if (!minted?.token || typeof window === "undefined") return null;
    try {
      return buildDevicePairingUrl(window.location.href, minted.token);
    } catch {
      return null;
    }
  }, [minted]);

  const transportLabel = session?.cookie_bound
    ? tr(locale, "HttpOnly Cookie · 10年免登", "HttpOnly Cookie · Persistent")
    : session?.principal === "local_owner"
      ? tr(locale, "本机回环免密连接", "Localhost Owner")
      : session?.principal === "readonly_viewer"
        ? tr(locale, "临时只读令牌", "Temporary Viewer Token")
        : tr(locale, "Bearer 访问令牌", "Bearer Token");

  return (
    <Drawer
      onClose={onClose}
      width="max-w-2xl"
      header={
        <div className="flex min-w-0 items-center gap-2.5">
          <span className="grid size-7 shrink-0 place-items-center rounded-control bg-inset text-foreground shadow-hairline">
            <KeyRound size={15} />
          </span>
          <div className="min-w-0">
            <h2 className="truncate text-body font-semibold text-foreground">
              {tr(locale, "设备与会话授权管理", "Device & Session Authorization")}
            </h2>
          </div>
        </div>
      }
    >
      <div className="min-h-0 flex-1 space-y-5 overflow-y-auto overscroll-contain p-4 sm:p-5">
        {actionError && (
          <p role="alert" className="rounded-control bg-fail-tint px-3 py-2 text-caption text-destructive">
            {actionError}
          </p>
        )}
        {bindFeedback && (
          <p role="status" className="rounded-control bg-inset px-3 py-2 text-caption text-foreground shadow-hairline">
            {bindFeedback}
          </p>
        )}

        {/* Current Session Status */}
        <section className="rounded-card bg-surface p-4 shadow-card">
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div>
              <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                {tr(locale, "当前会话凭据", "Current Session")}
              </div>
              <div className="mt-1.5 flex flex-wrap items-center gap-2">
                <Badge tone={canMutate ? "success" : "info"} size="md">
                  {canMutate
                    ? tr(locale, "操作权限 (Operator)", "Operator · Full Control")
                    : tr(locale, "只读权限 (Viewer)", "Viewer · Read-Only")}
                </Badge>
                <Badge tone="neutral" size="md">
                  {transportLabel}
                </Badge>
              </div>
            </div>

            {(session?.cookie_bound || hasStoredToken) && (
              <div className="flex flex-wrap items-center gap-2">
                {session?.device && (
                  <button
                    type="button"
                    disabled={signingOut}
                    onClick={() => void handleSignOutCurrent(true)}
                    className={cx(
                      "inline-flex h-8 items-center gap-1.5 rounded-control bg-fail-tint px-2.5 text-caption font-medium text-destructive transition-opacity hover:opacity-90 disabled:opacity-50",
                      FOCUS_RING,
                    )}
                  >
                    <ShieldOff size={13} />
                    {tr(locale, "退出并吊销本机", "Sign out & revoke")}
                  </button>
                )}
                <button
                  type="button"
                  disabled={signingOut}
                  onClick={() => void handleSignOutCurrent(false)}
                  className={cx(
                    "inline-flex h-8 items-center gap-1.5 rounded-control bg-inset px-2.5 text-caption font-medium text-muted-foreground shadow-hairline hover:bg-surface-hover hover:text-foreground disabled:opacity-50",
                    FOCUS_RING,
                  )}
                >
                  <LogOut size={13} />
                  {tr(locale, "退出登录", "Sign out")}
                </button>
              </div>
            )}
          </div>

          {session?.device && (
            <div className="mt-3 flex flex-wrap items-center gap-2 rounded-control bg-inset px-3 py-2 text-caption text-muted-foreground shadow-hairline">
              <Laptop size={14} className="shrink-0 text-foreground" />
              <span className="font-medium text-foreground">{session.device.label}</span>
              <span className="font-mono text-micro text-faint-foreground">({session.device.id})</span>
            </div>
          )}

          {session && session.can_mutate && !session.cookie_bound && session.principal !== "local_owner" && (
            <div className="mt-3 rounded-control bg-inset p-3 shadow-hairline">
              <p className="text-caption text-muted-foreground">
                {tr(
                  locale,
                  "当前通过 Bearer Token 访问。可立即为本浏览器签发独立设备凭据并转为 10 年 HttpOnly Cookie，清除本地明文 Token。",
                  "Signed in via Bearer token. Bind this browser to a dedicated 10-year HttpOnly cookie and clear localStorage secrets.",
                )}
              </p>
              <div className="mt-2.5 flex flex-wrap items-center gap-2">
                <input
                  type="text"
                  value={bindLabel}
                  maxLength={80}
                  onChange={(e) => setBindLabel(e.target.value)}
                  placeholder={defaultLabel}
                  className="h-9 min-w-[180px] flex-1 rounded-control bg-surface px-2.5 text-label text-foreground shadow-inset-field ring-1 ring-inset ring-line placeholder:text-faint-foreground focus:ring-ring focus:outline-none"
                />
                <button
                  type="button"
                  disabled={bindingBrowser}
                  onClick={() => void handleBindCurrentBrowser()}
                  className={cx(
                    "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control bg-primary px-3 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 disabled:opacity-50",
                    FOCUS_RING,
                  )}
                >
                  <ShieldCheck size={14} />
                  {bindingBrowser
                    ? tr(locale, "绑定中…", "Binding…")
                    : tr(locale, "绑定当前设备（10年免登）", "Bind this browser")}
                </button>
              </div>
            </div>
          )}
        </section>

        {/* Pair New Device Section */}
        {canMutate && (
          <section className="rounded-card bg-surface p-4 shadow-card">
            <div className="flex items-center gap-2">
              <Link2 size={15} className="text-foreground" />
              <h3 className="text-body font-semibold text-foreground">
                {tr(locale, "为手机 / Android / 平板生成免登配对链接", "Pair Another Device (Phone / iPad / Android)")}
              </h3>
            </div>
            <p className="mt-1 text-caption text-muted-foreground">
              {tr(
                locale,
                "每次签发都会生成独立的 sd1. 设备凭据（不影响当前桌面浏览器登录）。在目标设备打开链接后将自动转为 10 年 HttpOnly Cookie。",
                "Issues a standalone revocable sd1. credential without overwriting this browser's session. Opening the link on a target browser binds an HttpOnly cookie automatically.",
              )}
            </p>

            <div className="mt-3 grid gap-2.5 sm:grid-cols-[1fr_auto_auto]">
              <input
                type="text"
                value={pairLabel}
                maxLength={80}
                onChange={(e) => setPairLabel(e.target.value)}
                placeholder={tr(locale, "设备备注，如 Android 手机 / iPad", "Label, e.g. Android Phone / iPad")}
                className="h-9 min-w-0 rounded-control bg-inset px-3 text-label text-foreground shadow-inset-field ring-1 ring-inset ring-line placeholder:text-faint-foreground focus:bg-surface focus:ring-ring focus:outline-none"
              />
              <select
                value={pairRole}
                onChange={(e) => setPairRole(e.target.value === "viewer" ? "viewer" : "operator")}
                aria-label={tr(locale, "设备权限", "Device role")}
                className="h-9 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline ring-1 ring-inset ring-line focus:ring-ring focus:outline-none"
              >
                <option value="operator">
                  {tr(locale, "操作者 (可发主控/终端)", "Operator (Full access)")}
                </option>
                <option value="viewer">
                  {tr(locale, "只读观察 (仅查看)", "Viewer (Read-only)")}
                </option>
              </select>
              <button
                type="button"
                disabled={mintingPair}
                onClick={() => void handleMintPairing()}
                className={cx(
                  "inline-flex h-9 shrink-0 items-center justify-center gap-1.5 rounded-control bg-primary px-3 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                <Plus size={14} />
                {mintingPair
                  ? tr(locale, "生成中…", "Generating…")
                  : tr(locale, "生成配对链接", "Generate Link")}
              </button>
            </div>

            {mintError && (
              <p role="alert" className="mt-2.5 rounded-control bg-fail-tint px-3 py-2 text-caption text-destructive">
                {mintError}
              </p>
            )}

            {minted?.token && (
              <div className="mt-3 space-y-2.5 rounded-control bg-inset p-3 shadow-hairline">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-caption font-semibold text-foreground">
                    {tr(
                      locale,
                      `已为「${minted.device.label}」生成一次性配对凭据（请立即复制保存，关闭后不再显示）`,
                      `One-time credentials for "${minted.device.label}" (copy now; hidden once closed)`,
                    )}
                  </span>
                  <Badge tone={minted.device.role === "operator" ? "success" : "info"}>
                    {minted.device.role}
                  </Badge>
                </div>

                {pairingUrl && (
                  <div className="flex items-center gap-2 rounded-control bg-surface px-2.5 py-2 shadow-inset-field">
                    <code className="min-w-0 flex-1 truncate font-mono text-caption text-foreground">
                      {pairingUrl}
                    </code>
                    <button
                      type="button"
                      onClick={() => void copyText(pairingUrl, "url")}
                      className={cx(
                        "inline-flex h-7 shrink-0 items-center gap-1 rounded-chip bg-primary px-2 text-micro font-semibold text-primary-foreground",
                        FOCUS_RING,
                      )}
                    >
                      {copiedField === "url" ? <Check size={12} /> : <Copy size={12} />}
                      {copiedField === "url"
                        ? tr(locale, "已复制链接", "Copied")
                        : tr(locale, "复制直达链接", "Copy Link")}
                    </button>
                  </div>
                )}

                <div className="flex items-center gap-2 rounded-control bg-surface px-2.5 py-1.5 shadow-inset-field">
                  <code className="min-w-0 flex-1 truncate font-mono text-micro text-muted-foreground">
                    {minted.token}
                  </code>
                  <button
                    type="button"
                    onClick={() => void copyText(minted.token!, "token")}
                    className={cx(
                      "inline-flex h-7 shrink-0 items-center gap-1 rounded-chip bg-inset px-2 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover",
                      FOCUS_RING,
                    )}
                  >
                    {copiedField === "token" ? <Check size={12} /> : <Copy size={12} />}
                    {copiedField === "token"
                      ? tr(locale, "已复制 Token", "Copied")
                      : tr(locale, "复制 Token", "Copy Token")}
                  </button>
                </div>
              </div>
            )}
          </section>
        )}

        {/* Authorized Devices List */}
        {canMutate && (
          <section className="rounded-card bg-surface p-4 shadow-card">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-2">
                <Laptop size={15} className="text-foreground" />
                <h3 className="text-body font-semibold text-foreground">
                  {tr(locale, "已授权设备列表", "Authorized Devices")}
                </h3>
                <Badge tone="neutral" count={devices.length} />
              </div>
              <div className="flex items-center gap-3">
                <label className="inline-flex cursor-pointer items-center gap-1.5 text-caption text-muted-foreground select-none">
                  <input
                    type="checkbox"
                    checked={includeRevoked}
                    onChange={(e) => setIncludeRevoked(e.target.checked)}
                    className="size-3.5 rounded accent-[var(--primary)]"
                  />
                  {tr(locale, "显示已吊销", "Show revoked")}
                </label>
                <button
                  type="button"
                  disabled={loadingDevices}
                  onClick={() => void loadDevices()}
                  aria-label={tr(locale, "刷新设备列表", "Refresh devices")}
                  className={cx(
                    "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-caption text-muted-foreground shadow-hairline hover:bg-surface-hover hover:text-foreground disabled:opacity-50",
                    FOCUS_RING,
                  )}
                >
                  <RefreshCw size={12} className={loadingDevices ? "animate-spin" : ""} />
                  {tr(locale, "刷新", "Refresh")}
                </button>
              </div>
            </div>

            {listError ? (
              <p className="mt-3 rounded-control bg-wait-tint px-3 py-2 text-caption text-warning">
                {listError}
              </p>
            ) : devices.length === 0 ? (
              <p className="mt-3 rounded-control bg-inset px-3 py-4 text-center text-caption text-muted-foreground">
                {loadingDevices
                  ? tr(locale, "正在加载设备列表…", "Loading devices…")
                  : tr(
                      locale,
                      "暂无已绑定设备。勾选「记住此设备」登录或点击上方生成配对链接即可添加。",
                      "No bound devices yet. Sign in with 'Remember this device' or generate a pairing link above.",
                    )}
              </p>
            ) : (
              <ul className="mt-3 space-y-2">
                {devices.map((device) => {
                  const revoked = device.revoked_at_ms !== null;
                  const editing = editingId === device.id;
                  const confirming = confirmRevokeId === device.id;
                  return (
                    <li
                      key={device.id}
                      className={cx(
                        "rounded-control bg-inset p-3 shadow-hairline",
                        revoked && "opacity-70",
                      )}
                    >
                      <div className="flex flex-wrap items-start justify-between gap-2">
                        <div className="min-w-0 flex-1">
                          {editing ? (
                            <div className="flex flex-wrap items-center gap-1.5">
                              <input
                                type="text"
                                value={editLabel}
                                maxLength={80}
                                autoFocus
                                onChange={(e) => setEditLabel(e.target.value)}
                                onKeyDown={(e) => {
                                  if (e.key === "Enter") void handleSaveRename(device.id);
                                  if (e.key === "Escape") setEditingId(null);
                                }}
                                className="h-8 min-w-[160px] flex-1 rounded-control bg-surface px-2 text-label text-foreground ring-1 ring-ring focus:outline-none"
                              />
                              <button
                                type="button"
                                disabled={savingRenameId === device.id || !editLabel.trim()}
                                onClick={() => void handleSaveRename(device.id)}
                                className="inline-flex h-8 items-center gap-1 rounded-control bg-primary px-2.5 text-caption font-medium text-primary-foreground"
                              >
                                <Check size={12} />
                                {tr(locale, "保存", "Save")}
                              </button>
                              <button
                                type="button"
                                onClick={() => setEditingId(null)}
                                className="grid size-8 place-items-center rounded-control bg-surface text-muted-foreground hover:text-foreground"
                                aria-label={tr(locale, "取消", "Cancel")}
                              >
                                <X size={13} />
                              </button>
                            </div>
                          ) : (
                            <div className="flex flex-wrap items-center gap-1.5">
                              <span className="truncate text-label font-semibold text-foreground">
                                {device.label}
                              </span>
                              <Badge tone={device.role === "operator" ? "success" : "info"}>
                                {device.role}
                              </Badge>
                              {device.is_current && (
                                <Badge tone="purple">
                                  {tr(locale, "当前设备", "Current")}
                                </Badge>
                              )}
                              {revoked && (
                                <Badge tone="danger">
                                  {tr(locale, "已吊销", "Revoked")}
                                </Badge>
                              )}
                            </div>
                          )}

                          <div className="mt-1 flex flex-wrap items-center gap-x-2.5 gap-y-0.5 text-micro text-faint-foreground">
                            <span className="font-mono">{device.id}</span>
                            <span>
                              {tr(locale, "创建", "Created")}{" "}
                              <Ago ms={device.created_at_ms} />
                            </span>
                            <span>
                              {tr(locale, "最近活跃", "Last seen")}{" "}
                              <Ago ms={device.last_seen_at_ms} />
                            </span>
                            {revoked && device.revoked_at_ms !== null && (
                              <span>
                                {tr(locale, "吊销于", "Revoked")}{" "}
                                <Ago ms={device.revoked_at_ms} />
                              </span>
                            )}
                          </div>
                          {device.user_agent && (
                            <p
                              className="mt-1 truncate font-mono text-micro text-faint-foreground"
                              title={device.user_agent}
                            >
                              {device.user_agent}
                            </p>
                          )}
                        </div>

                        {!revoked && !editing && (
                          <div className="flex shrink-0 items-center gap-1.5">
                            <button
                              type="button"
                              onClick={() => {
                                setEditingId(device.id);
                                setEditLabel(device.label);
                                setConfirmRevokeId(null);
                              }}
                              title={tr(locale, "重命名设备", "Rename device")}
                              aria-label={tr(locale, "重命名设备", "Rename device")}
                              className={cx(
                                "grid size-8 place-items-center rounded-control bg-surface text-muted-foreground shadow-hairline hover:bg-surface-hover hover:text-foreground",
                                FOCUS_RING,
                              )}
                            >
                              <Pencil size={13} />
                            </button>
                            {confirming ? (
                              <div className="flex items-center gap-1">
                                <button
                                  type="button"
                                  disabled={revokingId === device.id}
                                  onClick={() => void handleRevoke(device)}
                                  className="inline-flex h-8 items-center gap-1 rounded-control bg-fail-tint px-2.5 text-caption font-semibold text-destructive hover:opacity-90 disabled:opacity-50"
                                >
                                  <ShieldOff size={12} />
                                  {revokingId === device.id
                                    ? tr(locale, "吊销中…", "Revoking…")
                                    : tr(locale, "确认吊销", "Confirm")}
                                </button>
                                <button
                                  type="button"
                                  onClick={() => setConfirmRevokeId(null)}
                                  className="grid size-8 place-items-center rounded-control bg-surface text-muted-foreground hover:text-foreground"
                                  aria-label={tr(locale, "取消吊销", "Cancel revoke")}
                                >
                                  <X size={13} />
                                </button>
                              </div>
                            ) : (
                              <button
                                type="button"
                                onClick={() => setConfirmRevokeId(device.id)}
                                className={cx(
                                  "inline-flex h-8 items-center gap-1 rounded-control bg-surface px-2 text-caption font-medium text-destructive shadow-hairline hover:bg-fail-tint",
                                  FOCUS_RING,
                                )}
                              >
                                <Trash2 size={12} />
                                {tr(locale, "吊销", "Revoke")}
                              </button>
                            )}
                          </div>
                        )}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </section>
        )}
      </div>
    </Drawer>
  );
}
